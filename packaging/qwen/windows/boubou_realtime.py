"""Assemble the private T1 Realtime application once in a fresh Windows process."""

import logging
import os
import re
import sys
from contextlib import ExitStack, contextmanager
from dataclasses import dataclass, replace
from pathlib import Path
from subprocess import Popen
from threading import Event
from typing import TYPE_CHECKING

import boubou_responses
import boubou_speech
import boubou_voice
import launch_llama
import parakeet
import pocket
import vad

if TYPE_CHECKING:
    from fastapi import FastAPI
    from speech_to_speech.api.openai_realtime.pipeline_unit import PipelineUnit

_started = False


@dataclass(frozen=True, repr=False)
class Realtime:
    app: "FastAPI"
    unit: "PipelineUnit"
    stop_event: Event
    model_process: Popen


def _unit(pipeline, vad_dir, create_model, stop_event, ledger):
    # Construct the pinned selections directly. Even with explicit arguments,
    # HfArgumentParser reads a sibling .args file next to the entry point.
    def select(spec, **settings):
        return pipeline.BackendSelection(spec, spec.normalize(spec.config_type(**settings)))

    profile = pipeline.ModuleArguments(
        stt="parakeet-tdt", llm_backend="responses-api", tts="pocket", torch_num_threads=1,
        num_pipelines=1, enable_llm_proxy=False, enable_live_transcription=False, log_transcripts=False,
    )
    model = replace(pipeline.LLM_BACKENDS[profile.llm_backend], create_handler=create_model)
    return pipeline._build_pipeline_unit(
        index=0, stop_event=stop_event, module_kwargs=profile, resource_ledger=ledger,
        vad_handler_kwargs=pipeline.VADHandlerArguments(
            vad="silero", smart_turn=True, smart_turn_model_path=str(vad_dir / vad.SMART_TURN),
            smart_turn_cpu_count=1, sample_rate=16000, min_silence_ms=30_000,
        ),
        stt_backend=select(pipeline.STT_BACKENDS[profile.stt], parakeet_tdt_device="cpu",
                           parakeet_tdt_model_name=parakeet.MODEL),
        llm_backend=select(model, model_name="qwen", responses_api_stream=True,
                           init_chat_prompt=boubou_voice.PROMPT, compact_history=False),
        # 1.1.0 resamples from a fixed 16 kHz pipeline to the client's requested rate.
        tts_backend=select(pipeline.TTS_BACKENDS[profile.tts], pocket_tts_device="cpu",
                           pocket_tts_language=pocket.LANGUAGE, pocket_tts_voice="alba",
                           pocket_tts_sample_rate=16000),
    )


def _prepare(pocket_dir, vad_dir, parakeet_dir, runner_key, link_key):
    # FastAPI imports OpenTelemetry propagators and looks up providers on
    # the first request. The private interpreter has no external plugins.
    # The SDK and Pocket also read settings at import time.
    for name in tuple(os.environ):
        if name.startswith(("OPENAI_", "AZURE_OPENAI_", "OTEL_")) or name in (
            "FASTAPI_OTEL_AUTO_CONFIGURE",
            "BOUBOU_LINK_KEY", "BOUBOU_REPLY_LANGUAGE", "HF_TOKEN", "HUGGING_FACE_HUB_TOKEN",
            "DEBUG_MIMI", "FIRST_CHUNK_LENGTH_SECONDS", "KPOCKET_TTS_ERROR_WITHOUT_EOS",
        ):
            del os.environ[name]
    pipeline = boubou_speech.prepare(pocket_dir=Path(pocket_dir), vad_dir=vad_dir)
    parakeet.install(parakeet_dir)
    # The host owns the display even without Link. Rich parses markup before
    # checking its quiet flag, so skip the conversation printer altogether.
    pipeline.console.print = lambda *args, **kwargs: None
    pipeline.set_log_transcripts(False)
    boubou_voice.set_reply_language("Always reply in English.")
    boubou_voice.preserve_qwen_user_turns()
    boubou_voice.keep_heard_wide_text()
    boubou_voice.disable_tool_prefetch()
    boubou_voice.wait_for_speech(runner_key, link_key)
    boubou_voice.set_spoken_rules()
    boubou_voice.end_input_on_request()
    return pipeline


@contextmanager
def application(*, server_dir, model_dir, parakeet_dir, pocket_dir, vad_dir, luid, node,
                runner_key: bytes, link_key: str | None = None):
    """Keep the private model alive until the owner has stopped and joined the workers."""
    global _started
    if type(runner_key) is not bytes or not re.fullmatch(b"[0-9a-f]{64}", runner_key):
        raise ValueError("Invalid Windows runner key")
    if link_key is not None and (type(link_key) is not str or not re.fullmatch("[0-9a-f]{32}", link_key)):
        raise ValueError("Invalid Windows Link key")
    # The hooks are process-wide. The Responses handler captures both prompt
    # builders by value on import, before any handler is constructed.
    if _started or "speech_to_speech.LLM.base_openai_compatible_language_model" in sys.modules:
        raise RuntimeError("Windows T1 requires a fresh runner process")
    _started = True
    stop_event = Event()
    ledger = []
    server = model = None
    with ExitStack() as lifetime:
        # Pocket's tokenizer can log part of a reply even at warning level.
        lifetime.callback(logging.disable, logging.root.manager.disable)
        logging.disable(logging.CRITICAL)

        def create_model(context, _config):
            nonlocal server, model
            server = lifetime.enter_context(launch_llama.launch(server_dir, model_dir, luid=luid, node=node))
            model = lifetime.enter_context(boubou_responses.handler(
                server, context.stop_event, context.queue_in, context.queue_out,
                cancel_scope=context.cancel_scope, speculative_turns=context.speculative_turns,
            ))
            return model

        try:
            vad_dir = Path(vad_dir).absolute()
            pipeline = _prepare(pocket_dir, vad_dir, parakeet_dir, runner_key, link_key)
            from speech_to_speech.api.openai_realtime import server as realtime

            unit = _unit(pipeline, vad_dir, create_model, stop_event, ledger)
            app = realtime.create_app(pool=[unit], stop_event=stop_event)
            # 1.1.0 enables FastAPI's HTML documentation and schema by default.
            # Keep only the private runner's API routes, even for an authenticated host.
            app.router.routes[:] = [route for route in app.routes if route.path.startswith("/v1/")]
            if server is None or server.process.poll() is not None:
                raise RuntimeError("The Windows model server exited")
        except Exception:
            # A backend error may include a path, model input or HTTP details.
            raise RuntimeError("Could not start the Windows T1 voice pipeline") from None
        finally:
            # 1.1.0 records each finished handler even when a later setup fails.
            # The Responses context owns its handler and closes before the server.
            for handler in ledger:
                if handler is not model:
                    lifetime.callback(handler.cleanup)
            lifetime.callback(stop_event.set)

        yield Realtime(app, unit, stop_event, server.process)
