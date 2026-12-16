"""Exercise the staged Realtime composition without a GPU or model weights."""

import base64
import logging
import os
import secrets
import subprocess
import sys
import traceback
import unittest
from contextlib import ExitStack, contextmanager
from http.server import HTTPServer
from pathlib import Path
from tempfile import TemporaryDirectory
from threading import Event, Thread
from unittest.mock import Mock, patch


PRIVATE = Path(sys.executable).with_name("python311._pth").is_file()


class RealtimeTest(unittest.TestCase):
    def run_case(self, case):
        import build_runtime
        from test_responses import Fixture

        http = self.enterContext(HTTPServer(("127.0.0.1", 0), Fixture))
        http.mode = 503 if case == "warmup" else 200
        http.requests, http.cut, http.resume = [], False, Event()
        http.resume.set()
        worker = Thread(target=http.serve_forever, args=(0.01,))
        worker.start()
        self.addCleanup(worker.join)
        self.addCleanup(http.shutdown)

        work = Path(self.enterContext(TemporaryDirectory()))
        env = dict(os.environ, OPENAI_LOG="debug", OPENAI_API_KEY="ambient-key", AZURE_OPENAI_AD_TOKEN="ambient-ad",
                   OPENAI_BASE_URL="https://unused.invalid", BOUBOU_REPLY_LANGUAGE="French",
                   FASTAPI_OTEL_AUTO_CONFIGURE="true", OTEL_PROPAGATORS="tracecontext,baggage,b3",
                   OTEL_PYTHON_TRACER_PROVIDER="sdk_tracer_provider",
                   BOUBOU_LINK_KEY="a" * 32, DEBUG_MIMI="1", FIRST_CHUNK_LENGTH_SECONDS="invalid")
        # Discovery puts the checkout first. Start a fresh interpreter with
        # python311._pth, or stage the same scripts separately on Linux.
        if not PRIVATE:
            build_runtime.stage_scripts(work)
            env["PYTHONPATH"] = os.pathsep.join([str(work), *sys.path])
        result = subprocess.run(
            [sys.executable, "-I" if PRIVATE else "-P", "-B", str(Path(__file__).resolve()), case,
             str(http.server_port)], cwd=work, env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=180,
        )
        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertNotIn(b"private-fixture", result.stdout)
        for path, headers, body in http.requests:
            self.assertEqual((path, body["model"]), ("/v1/responses", "qwen"))
            self.assertTrue(headers.get("Authorization", "").startswith("Bearer "))
            self.assertFalse("ambient-key" in str(headers))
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

    def test_link_speech_skips_the_model(self):
        warmup, = self.run_case("linked")
        self.assertFalse(warmup.get("stream"))

    def test_warmup_failure(self):
        self.assertEqual(len(self.run_case("warmup")), 1)

    def test_pocket_failure_after_warmup(self):
        self.assertEqual(len(self.run_case("pocket")), 1)

    def test_model_exits_during_pocket_setup(self):
        self.assertEqual(len(self.run_case("exited")), 1)


def check_application(runner, key, link):
    import openai
    import torch
    from fastapi.testclient import TestClient
    from speech_to_speech.LLM.responses_api_language_model import ResponsesApiModelHandler
    from speech_to_speech.pipeline.messages import AUDIO_RESPONSE_DONE, GenerateResponseRequest, TTSInput
    from speech_to_speech.pipeline.transcript_logging import transcript_for_log
    from starlette.websockets import WebSocketDisconnect

    unit = runner.unit
    vad, stt, notifier, model, processor, tts = unit.handlers
    assert openai.azure_ad_token is None
    assert "FASTAPI_OTEL_AUTO_CONFIGURE" not in os.environ
    assert torch.get_num_threads() == 1
    assert vad.vad == "silero" and vad.iterator.min_silence_samples == 30 * 16000
    assert vad.smart_turn_analyzer is not None
    assert stt.backend == "nano_parakeet" and stt.device == tts.device == "cpu"
    assert (tts.voice, tts.language) == ("alba", "english_2026-10")
    assert vad.sample_rate == stt.sample_rate == tts.sample_rate == 16000
    assert isinstance(model, ResponsesApiModelHandler) and model.stream and not model.enable_lang_prompt
    assert model.queue_in is notifier.queue_out is unit.text_prompt_queue
    assert model.queue_out is processor.queue_in
    assert model.cancel_scope is unit.cancel_scope is tts.cancel_scope
    assert model.speculative_turns is unit.service.speculative_turns is vad.speculative_turns
    assert all(handler.stop_event is runner.stop_event for handler in unit.handlers)
    assert not runner.stop_event.is_set() and not model.client.is_closed()
    assert "private-fixture" not in transcript_for_log("private-fixture")
    logging.getLogger("pocket_tts.models.text_chunking").warning("private-fixture")

    def read(item):
        # The fixture supplies 64 ms of 24 kHz audio to the real Pocket handler.
        blocks = list(tts.process(item))
        assert [len(block) for block in blocks] == [512, 512]
        return b"".join(block.tobytes() for block in blocks)

    with TestClient(runner.app) as client:
        header = ("boubou-runner-key", key.decode())
        assert client.get("/v1/pool").status_code == 403
        assert client.get("/v1/pool", headers=[header, header]).status_code == 403
        assert client.get("/v1/pool", headers=[header]).json()["size"] == 1
        for path in ("/docs", "/docs/oauth2-redirect", "/redoc", "/openapi.json"):
            assert client.get(path).status_code == 403
            assert client.get(path, headers=[header]).status_code == 404
        # 1.1.0 mounts both proxy routes even when forwarding is disabled.
        assert client.post("/v1/responses", headers=[header]).status_code == 501
        try:
            with client.websocket_connect("/v1/realtime", headers={"boubou-runner-key": link or "wrong"}):
                raise AssertionError("Accepted a wrong runner key")
        except WebSocketDisconnect as error:
            assert error.code == 1008 and unit.session is None

        with client.websocket_connect("/v1/realtime", headers={header[0]: header[1]}) as ws:
            assert ws.receive_json()["type"] == "session.created"
            session = unit.session.session_id
            state = unit.service._state(session)
            state.generation_done_tool_calls["reply"] = {"call"}
            assert not unit.service.response.maybe_start_tool_followup_prefetch(session)
            state.generation_done_tool_calls.clear()
            ws.send_json({"type": "boubou.input_audio_boundary"})
            speak = {"type": "boubou.link.speak", "event_id": "line", "text": "private-fixture"}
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
                assert tts.queue_in.get_nowait() is item
                audio = read(item)
                assert list(tts.process(tts.queue_in.get_nowait())) == [AUDIO_RESPONSE_DONE]
                events = unit.service.encode_audio_chunk(session, audio, item.response_key)
                events += unit.service.finish_audio_output(session, item.response_key)
                deltas = (e.delta for e in events if e.type == "response.output_audio.delta")
                assert sum(len(base64.b64decode(delta)) for delta in deltas) == 1536 * 2
                return

            read(TTSInput(text="private-fixture"))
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


def exercise(case, port):
    import boubou_realtime
    import boubou_speech
    import boubou_voice
    import launch_llama
    import parakeet
    import pocket
    import vad

    root = Path.cwd()
    site = Path(sys.executable).parent / "Lib/site-packages" if PRIVATE else root
    for module in (boubou_realtime, boubou_voice, boubou_speech, launch_llama):
        assert Path(module.__file__).parent == site
    sys.argv[:] = [str(root / "runner.py"), "--log_transcripts"]
    (root / "runner.args").write_text("--num_pipelines 3 --enable_llm_proxy --log_transcripts --device cuda")
    logging.basicConfig(level=logging.DEBUG, force=True)
    key = secrets.token_hex(32).encode()
    link = secrets.token_hex(16) if case == "linked" else None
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
            voice.return_value.generate_audio_stream.return_value = iter([torch.zeros(1536)])
            if case == "pocket":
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
        def launch(server_dir, model_dir, *, luid, node):
            assert (server_dir, model_dir, luid, node) == (root / "server", root / "model", 42, 2)
            try:
                yield launch_llama.Server(f"http://127.0.0.1:{port}/v1", secrets.token_hex(32), process)
            finally:
                assert client.call_args.kwargs["http_client"].is_closed
                process.poll.return_value = 0

        patches.enter_context(patch.object(launch_llama, "launch", launch))
        if case in ("warmup", "pocket", "exited"):
            with check.assertRaises(RuntimeError) as error:
                with boubou_realtime.application(**options):
                    raise AssertionError("Accepted a startup failure")
            assert "private-fixture" not in "".join(traceback.format_exception(error.exception))
        else:
            with boubou_realtime.application(**options) as runner:
                assert runner.model_process is process
                check_application(runner, key, link)
            assert runner.stop_event.is_set()
            assert not hasattr(runner.unit.handlers[1], "model")
        with check.assertRaisesRegex(RuntimeError, "fresh runner"), boubou_realtime.application(**options):
            raise AssertionError("Reused the interpreter")
        assert process.poll() == 0
        verify.assert_called_once_with(root / "tts")
        load.assert_called_once_with(root / "stt")
        analyzer.assert_called_once_with(model_path=str(graph), threshold=0.5, cpu_count=1)


if __name__ == "__main__":
    exercise(*sys.argv[1:])
