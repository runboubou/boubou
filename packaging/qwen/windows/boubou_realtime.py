"""Run the private T1 Realtime application once in a fresh Windows process."""

import logging
import os
import re
import socket
import sys
from contextlib import ExitStack, contextmanager
from dataclasses import dataclass, replace
from pathlib import Path
from subprocess import Popen
from threading import Event, Thread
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
SHUTDOWN_TIMEOUT = 10


class ModelStopped(RuntimeError):
    """The model process ended by itself. The app knows this exit status."""
    exit_status = 71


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
        tts_backend=select(pipeline.TTS_BACKENDS[profile.tts], pocket_tts_device="cpu",
                           pocket_tts_language=pocket.LANGUAGE, pocket_tts_voice="alba",
                           pocket_tts_sample_rate=boubou_voice.SPEECH_RATE),
    )


def _prepare(pocket_dir, vad_dir, parakeet_dir, runner_key, link_key):
    # FastAPI imports OpenTelemetry propagators and looks up providers on
    # the first request. The private interpreter has no external plugins.
    # The SDK, Pocket and websockets also read settings at import time.
    for name in tuple(os.environ):
        if name.startswith(("OPENAI_", "AZURE_OPENAI_", "OTEL_", "WEBSOCKETS_")) or name in (
            "FASTAPI_OTEL_AUTO_CONFIGURE",
            "BOUBOU_LINK_KEY", "BOUBOU_REPLY_LANGUAGE", "HF_TOKEN", "HUGGING_FACE_HUB_TOKEN",
            "DEBUG_MIMI", "FIRST_CHUNK_LENGTH_SECONDS", "KPOCKET_TTS_ERROR_WITHOUT_EOS",
        ):
            del os.environ[name]
    pipeline = boubou_speech.prepare(pocket_dir=Path(pocket_dir), vad_dir=vad_dir)
    if Path(parakeet_dir).exists():
        parakeet.install(parakeet_dir)
    else:
        boubou_voice.leave_out_recognition()
    # The host owns the display even without Link. Rich parses markup before
    # checking its quiet flag, so skip the conversation printer altogether.
    pipeline.console.print = lambda *args, **kwargs: None
    pipeline.set_log_transcripts(False)
    boubou_voice.set_reply_language("Always reply in English.")
    boubou_voice.preserve_qwen_user_turns()
    boubou_voice.note_stopped_requests()
    boubou_voice.keep_heard_wide_text()
    boubou_voice.disable_tool_prefetch()
    boubou_voice.drop_failure_text()
    boubou_voice.wait_for_speech(runner_key, link_key, os.environ.pop("BOUBOU_DECISION_MODEL", None))
    boubou_voice.set_spoken_rules()
    boubou_voice.end_input_on_request()
    boubou_voice.speak_at_24k()
    return pipeline


@contextmanager
def application(*, server_dir, model_dir, parakeet_dir, pocket_dir, vad_dir, luid, node,
                runner_key: bytes, link_key: str | None = None, _supervision=None):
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
            server = lifetime.enter_context(launch_llama.launch(
                server_dir, model_dir, luid=luid, node=node, _supervision=_supervision,
            ))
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
            # speech-to-speech enables FastAPI's HTML documentation and schema by default.
            # Keep only the private runner's API routes, even for an authenticated host.
            app.router.routes[:] = [route for route in app.routes if route.path.startswith("/v1/")]
            if server is None or server.process.poll() is not None:
                raise RuntimeError("The Windows model server exited")
        except Exception:
            # A backend error may include a path, model input or HTTP details.
            raise RuntimeError("Could not start the Windows T1 voice pipeline") from None
        finally:
            # speech-to-speech records each finished handler even when a later setup fails.
            # The Responses context owns its handler and closes before the server.
            for handler in ledger:
                if handler is not model:
                    lifetime.callback(handler.cleanup)
            lifetime.callback(stop_event.set)
            if _supervision is not None:
                # Setup can fail before the caller enters this context.
                lifetime.callback(_supervision.closing.set)

        yield Realtime(app, unit, stop_event, server.process)


def _server(runner, stopping, failed):
    import uvicorn
    from uvicorn.lifespan.on import LifespanOn

    async def channel(scope, receive, send):
        if scope["type"] == "http":
            await send({"type": "http.response.start", "status": 403,
                        "headers": [(b"content-length", b"0"), (b"connection", b"close")]})
            return await send({"type": "http.response.body", "body": b""})
        if scope["type"] == "websocket" and (scope["raw_path"] != b"/v1/realtime" or stopping()):
            return await send({"type": "websocket.close", "code": 1008})
        return await runner.app(scope, receive, send)

    class Lifespan(LifespanOn):
        async def startup(self):
            await super().startup()
            # Uvicorn 0.57.0 checks should_exit on the lifespan, not the
            # server, between ASGI startup and listening on a supplied socket.
            if self.shutdown_event.is_set():
                raise RuntimeError
            if not self.should_exit and stopping():
                await self.shutdown()
                self.should_exit = True

    class Server(uvicorn.Server):
        async def startup(self, sockets):
            try:
                await super().startup(sockets)
            except Exception:
                # With a supplied socket Uvicorn skips shutdown if listen fails.
                failed.set()
                if self.lifespan.startup_event.is_set() and not self.lifespan.shutdown_event.is_set():
                    await self.lifespan.shutdown()
                raise

        async def _wait_tasks_to_complete(self):
            try:
                await super()._wait_tasks_to_complete()
            finally:
                # Uvicorn 0.57.0 limits this wait, then shuts down the lifespan.
                # Release stalled writes first. The router closes its session
                # during lifespan shutdown and can wait on the same writer.
                for connection in self.server_state.connections:
                    connection.transport.abort()

    config = uvicorn.Config(
        channel, workers=1, loop="asyncio", http="h11", ws="websockets-sansio", interface="asgi3",
        lifespan="on", proxy_headers=False, forwarded_allow_ips=[], ws_per_message_deflate=False,
        log_config=None, access_log=False, server_header=False, timeout_graceful_shutdown=2,
    )
    config.load()
    config.lifespan_class = Lifespan
    return Server(config)


def check_reservation(sock: socket.socket):
    """Require a private, bound IPv4 loopback TCP socket that has not started listening."""
    try:
        sock.set_inheritable(False)
        host, port = sock.getsockname()
        # A socket wrapped around an existing handle can have a caller-supplied type.
        if (sock.family != socket.AF_INET or sock.type != socket.SOCK_STREAM
                or sock.getsockopt(socket.SOL_SOCKET, socket.SO_TYPE) != socket.SOCK_STREAM
                or sock.proto not in (0, socket.IPPROTO_TCP) or host != "127.0.0.1" or not port
                or sock.getsockopt(socket.SOL_SOCKET, socket.SO_ACCEPTCONN)):
            raise ValueError
        try:
            sock.getpeername()
        except OSError:
            pass
        else:
            raise ValueError
    except (OSError, ValueError):
        raise ValueError("Invalid Windows Realtime socket") from None


def serve(sock: socket.socket, owner_stop: Event, **options):
    """Own a reserved socket and run until the owner stops this dedicated process."""
    with sock:
        check_reservation(sock)
        if owner_stop.is_set():
            return
        try:
            _run(sock, owner_stop, options)
        except ModelStopped:
            raise ModelStopped("The Windows T1 model server exited") from None
        except (Exception, SystemExit):
            raise RuntimeError("The Windows T1 Realtime service failed") from None


def _run(sock, owner_stop, options):
    runner = server = None
    failed, closing, finished = Event(), Event(), Event()
    supervision = launch_llama.Supervision(closing)

    def work(handler):
        try:
            handler.run()
            if not closing.is_set():
                failed.set()
        except BaseException:
            # Do not let threading.excepthook print private worker errors.
            failed.set()

    def stopping():
        if server is not None and server.started and not server.should_exit:
            # Windows' ProactorEventLoop closes the listener on an accept error.
            if sock.fileno() == -1 or server.lifespan.shutdown_event.is_set():
                failed.set()
        process = supervision.process
        if ((runner is not None and runner.stop_event.is_set())
                or (process is not None and process.poll() is not None)):
            if not closing.is_set():
                failed.set()
        return failed.is_set() or owner_stop.is_set()

    def watch():
        try:
            while not closing.wait(0.05) and not stopping():
                pass
        except BaseException:
            failed.set()
        if server is not None:
            server.should_exit = True
        # Uvicorn's grace period excludes the lifespan, native workers and
        # application cleanup. Never unwind their resources under a live worker.
        if not finished.wait(SHUTDOWN_TIMEOUT):
            try:
                if supervision.process is not None:
                    supervision.note_exit()
                    supervision.process.kill()
            finally:
                os._exit(ModelStopped.exit_status if supervision.model_stopped else 1)

    monitor = Thread(target=watch)
    monitor.start()
    try:
        with application(**options, _supervision=supervision) as runner, ExitStack() as workers:
            try:
                supervision.process = runner.model_process
                if len(runner.unit.handlers) != 6:
                    raise RuntimeError
                server = _server(runner, stopping, failed)
                for handler in runner.unit.handlers:
                    if stopping():
                        break
                    worker = Thread(target=work, args=(handler,))
                    worker.start()
                    workers.callback(worker.join)
                if not stopping():
                    try:
                        server.run(sockets=[sock])
                    except SystemExit:
                        # The pinned server calls sys.exit on lifespan refusal.
                        if not owner_stop.is_set() or server.lifespan.startup_failed:
                            raise
                    if (not owner_stop.is_set() or server.lifespan.error_occurred
                            or server.lifespan.shutdown_failed):
                        failed.set()
            finally:
                closing.set()
                sock.close()
                runner.stop_event.set()
        if failed.is_set():
            raise RuntimeError
    finally:
        finished.set()
        closing.set()
        monitor.join()
        if supervision.model_stopped:
            raise ModelStopped
