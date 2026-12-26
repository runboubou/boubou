"""Load only the Rust-verified Pocket English/Alba files in a dedicated runner."""

import os
import stat
from pathlib import Path

REPO = "kyutai/pocket-tts-without-voice-cloning"
LANGUAGE = "english_2026-10"
REVISION = "a7056f505a4a8ca72d8b5fb1440071d6f1a35739"
TOKENIZER_REVISION = "00eac05ed3d16bdc3f6b5d598874019c34a89214"
WEIGHTS = f"hf://{REPO}/languages/{LANGUAGE}/model.safetensors@{REVISION}"
ALBA = f"hf://{REPO}/languages/{LANGUAGE}/embeddings/alba.safetensors@{REVISION}"
TOKENIZER = f"hf://{REPO}/languages/english_2026-09/tokenizer.json@{TOKENIZER_REVISION}"


def relative_path(uri):
    """The snapshot location for one of this loader's pinned resource URIs."""
    prefix = f"hf://{REPO}/"
    if uri not in (WEIGHTS, ALBA, TOKENIZER):
        raise ValueError("Unexpected Pocket TTS resource")
    name, revision = uri.removeprefix(prefix).rsplit("@", 1)
    return Path("hub", f"models--{REPO.replace('/', '--')}", "snapshots", revision, name)


def verified_paths(root, paths):
    """Resolve exactly the paths Rust already verified, without following cache symlinks."""
    root = Path(root)
    expected = {relative_path(uri).as_posix() for uri in (WEIGHTS, ALBA, TOKENIZER)}
    if len(paths) != len(expected) or any(not isinstance(path, str) for path in paths):
        raise ValueError("Expected exactly three Pocket TTS paths")
    if len(set(paths)) != len(paths) or set(paths) != expected:
        raise ValueError("Unexpected Pocket TTS paths")
    if not stat.S_ISDIR(root.lstat().st_mode):
        raise ValueError("Expected a real Pocket cache directory")
    result = {}
    for uri in (WEIGHTS, ALBA, TOKENIZER):
        current = root
        parts = relative_path(uri).parts
        for index, part in enumerate(parts):
            current = current / part
            mode = current.lstat().st_mode
            if not (stat.S_ISREG(mode) if index == len(parts) - 1 else stat.S_ISDIR(mode)):
                raise ValueError("Expected real Pocket TTS cache files and directories")
        result[uri] = current
    return result


def load(root, paths):
    """Return the CPU model and Alba state; this mutates SDK resolvers in this child only."""
    files = verified_paths(root, paths)
    os.environ.update(HF_HUB_OFFLINE="1", HF_HUB_DISABLE_TELEMETRY="1")
    os.environ.pop("POCKET_TTS_SAVE_WEIGHTS", None)
    from pocket_tts import TTSModel
    from pocket_tts.models import tts_model
    from pocket_tts.modules import text_conditioner

    def local_file(uri):
        try:
            return files[uri]
        except (KeyError, TypeError):
            # The SDK first attempts gated cloning weights, then the pinned public weights.
            raise ValueError("Unexpected Pocket TTS resource") from None

    tts_model.download_if_necessary = text_conditioner.download_if_necessary = local_file
    model = TTSModel.load_model(language=LANGUAGE)
    model.to("cpu")
    if model.sample_rate != 24000 or model.has_voice_cloning is not False:
        raise ValueError("Expected 24 kHz Pocket TTS without voice cloning")
    state = model.get_state_for_audio_prompt(files[ALBA])
    return model, state


def pcm_source(model, state, voice):
    """Serialize readings until both native workers and their consumer have finished."""
    import asyncio
    import logging
    import queue
    import threading
    import time
    from types import SimpleNamespace

    # Pocket logs the raw exception from its producer; this process handles it privately.
    logging.getLogger("pocket_tts.models.tts_model").disabled = True
    lease, stop = threading.Lock(), threading.Event()

    class Adapter:
        language = LANGUAGE

        def __init__(self):
            self.model = model

        def process(self, item):
            for audio in self.model.generate_audio_stream(state, item.text):
                if audio.ndim != 1 or not audio.isfinite().all().item():
                    raise ValueError("Invalid generated audio")
                if audio.numel():
                    # Pocket's own streaming conversion, with explicit little-endian output.
                    yield (audio.clamp(-1, 1) * 32767).short().cpu().numpy().astype("<i2", copy=False).tobytes()

    adapter = Adapter()
    voice.finish_pocket_streams(adapter, stop, lambda _: stop.set())
    finished, failed = object(), object()

    async def pcm(text, speaker):
        if not lease.acquire(blocking=False):
            raise voice.Unsettled("The voice is still in use.")
        stop.clear()
        consumer_done = threading.Event()
        handoff = threading.Lock()
        producer_finished = consumer_finished = False
        chunks = queue.Queue(maxsize=8)

        def put(value):
            while not consumer_done.is_set():
                try:
                    chunks.put(value, timeout=0.05)
                    return
                except queue.Full:
                    pass

        def work():
            nonlocal producer_finished
            terminal = failed
            try:
                for chunk in adapter.process(SimpleNamespace(text=text, response_key=None)):
                    put(chunk)
                terminal = finished
            except Exception:
                pass
            finally:
                # The adapter has drained and joined its SDK workers before this handoff.
                with handoff:
                    producer_finished = True
                    if consumer_finished:
                        lease.release()
                put(terminal)

        try:
            threading.Thread(target=work, daemon=True).start()
        except BaseException:
            lease.release()
            raise
        try:
            deadline = time.monotonic() + voice.INFERENCE_IDLE
            while True:
                left = deadline - time.monotonic()
                if left <= 0:
                    raise voice.Stalled("The voice made no progress.")
                try:
                    item = await asyncio.to_thread(chunks.get, True, min(left, 0.1))
                except queue.Empty:
                    continue
                if item is finished:
                    return
                if item is failed:
                    raise RuntimeError("The reading failed.")
                deadline = time.monotonic() + voice.INFERENCE_IDLE
                yield item
        finally:
            stop.set()
            consumer_done.set()
            with handoff:
                consumer_finished = True
                if producer_finished:
                    lease.release()

    def wait_for_idle():
        deadline = time.monotonic() + voice.IDLE_PATIENCE
        while lease.locked():
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                return False
            time.sleep(min(0.05, remaining))
        return True

    return pcm, wait_for_idle


def private_app(key, model, state, voice, *, voices=None):
    """Expose only the authenticated speech endpoint."""
    from fastapi import FastAPI
    from fastapi.responses import JSONResponse

    pcm, wait_for_idle = pcm_source(model, state, voice)

    def invalid(param, message, code="invalid_request", status=400):
        kind = "server_error" if status >= 500 else "invalid_request_error"
        error = {"type": kind, "code": code, "param": param, "message": message}
        return JSONResponse({"error": error}, status_code=status, headers={"Cache-Control": "no-store"})

    def departed():
        return invalid(None, "The client left before the request was complete.")

    app = FastAPI(docs_url=None, redoc_url=None, openapi_url=None)
    voice.register_idle(app, wait_for_idle)
    voice.register_speech(app, {"default": None} if voices is None else voices, pcm,
                          invalid=invalid, departed=departed,
                          wait_for_idle=wait_for_idle, backend="torch")
    return voice.runner_access(key)(app)


def _local_voice():
    """Load the adjacent packaged voice helper without consulting the import path."""
    import importlib.util

    directory = Path(__file__).resolve().parent
    source = directory / "voice.py"
    if source.resolve().parent != directory or not source.is_file():
        raise RuntimeError("Cannot load the packaged voice helper.")
    spec = importlib.util.spec_from_file_location("voice", source)
    voice = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(voice)
    return voice


def main(args):
    """Serve the three verified files over the inherited private channel."""
    if len(args) != 5 or args[0] != "serve-speech":
        raise SystemExit("Expected serve-speech <cache> <weights> <alba> <tokenizer>.")

    import signal
    import sys
    from contextlib import contextmanager
    from tempfile import TemporaryDirectory

    @contextmanager
    def clean_on_term():
        previous = signal.signal(signal.SIGTERM, lambda number, frame: sys.exit(128 + number))
        try:
            yield
        finally:
            signal.signal(signal.SIGTERM, previous)

    voice = _local_voice()
    listener, key = voice.private_channel()
    with listener, clean_on_term(), TemporaryDirectory(prefix="boubou-speech-") as work:
        os.environ.update(HF_HUB_OFFLINE="1", HF_HUB_DISABLE_TELEMETRY="1", XDG_CACHE_HOME=f"{work}/cache")
        with voice.exit_on_term(work):
            model, state = load(args[1], tuple(args[2:]))
            import uvicorn

            app = private_app(key, model, state, voice, voices={relative_path(ALBA).stem: None})
        uvicorn.Server(uvicorn.Config(app, log_level="warning")).run(sockets=[listener])


if __name__ == "__main__":
    import sys

    main(sys.argv[1:])
