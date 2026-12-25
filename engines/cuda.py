"""Run the pinned HF conversation on an NVIDIA GPU, using only assets prepared by Boubou."""

import ctypes
import fcntl
import importlib.util
import json
import logging
import math
import os
import shutil
import socket
import subprocess
import sys
import sysconfig
import threading
import time
from contextlib import ExitStack, contextmanager, suppress
from functools import partial
from http.client import HTTPResponse
from pathlib import Path
from tempfile import TemporaryDirectory, gettempdir, mkdtemp
from types import SimpleNamespace

HERE = Path(__file__).resolve().parent
# The macOS entry owns process setup, the chosen voices and the SDK fixes. Only engines and weights differ.
_spec = importlib.util.spec_from_file_location("voice", HERE / "voice.py")
voice = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(voice)

PARAKEET = "models--nvidia--parakeet-tdt-0.6b-v3"
LLM = "models--unsloth--Qwen3.5-4B-GGUF"

TTS = {
    **voice.TTS,
    # The PyTorch package loads the model by repository name and the voice from a file.
    "kokoro": lambda path: ["--tts", "kokoro", "--kokoro_device", "cuda", "--kokoro_lang_code", "a",
                            "--kokoro_voice", str(Path(path, "voices/af_heart.pt"))],
    "omnivoice": lambda path: ["--tts", "omnivoice", "--omnivoice_model_name", path,
                               "--omnivoice_device", "cuda", "--omnivoice_language", "en",
                               "--omnivoice_voice_clone_prompt", str(voice.VOICES / "omnivoice.prompt")],
}


# An inert selector for the pinned handler. Even an unmodified HTTP client
# cannot turn this into a request to a network service.
MODEL_URL = "boubou://model/v1"
# On cards older than RTX 30, the driver compiles GPU code during the first start.
START_TIMEOUT = 300
# The runner's exit status when its model ends by itself. Boubou knows it.
MODEL_STOPPED = 71
# The model server's context with its one slot. Realtime events that would overflow it are refused.
CONTEXT_TOKENS = 32768

# The runner already has threads when it builds the LLM. Set PR_SET_PDEATHSIG
# in a fresh interpreter, outside the interval between fork and exec. Check for
# parent loss before prctl took effect as well.
START_MODEL = """
import ctypes, os, signal, sys
if ctypes.CDLL(None).prctl(1, signal.SIGKILL, 0, 0, 0) or os.getppid() != int(sys.argv[1]):
    sys.exit(1)
os.execv(sys.argv[2], sys.argv[2:])
"""


class ModelError(RuntimeError):
    """Only these fixed messages may reach the launcher's startup diagnostics."""


def stop_model(server):
    server.kill()
    try:
        server.wait(timeout=5)
    except subprocess.TimeoutExpired:
        raise ModelError("The packaged language model did not stop.") from None


def watch_model(server, stopping, work=None):
    """End the runner, after removing its temporary folder `work`, if the model ends before `stopping`."""
    while not stopping.wait(0.1):
        if server.poll() is None:
            continue
        # Boubou stops the whole process group at once. The model can be gone before this runner knows.
        if stopping.wait(0.5):
            return
        with suppress(OSError):
            os.write(2, b"The packaged language model stopped.\n")
        if work:
            shutil.rmtree(work, ignore_errors=True)
        os._exit(MODEL_STOPPED)


def model_peer(sock, server):
    # The first field of Linux's struct ucred is the peer PID. Check after
    # connect and before sending anything, including the readiness probe.
    return sock.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED) == server.pid and server.poll() is None


def ready_socket(server, address):
    while server.poll() is None:
        try:
            with socket.socket(socket.AF_UNIX) as probe:
                probe.settimeout(1)
                probe.connect(address)
                if not model_peer(probe, server):
                    break
                probe.sendall(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                with HTTPResponse(probe) as response:
                    response.begin()
                    if (response.status == 200 and json.loads(response.read(256)) == {"status": "ok"}
                            and server.poll() is None):
                        return
                    if response.status != 503:
                        break
        except (ConnectionRefusedError, TimeoutError):
            pass
        time.sleep(0.1)
    raise ModelError("Could not start the packaged language model.")


@contextmanager
def socket_directory():
    # Keep --host short and free of commas regardless of TMPDIR.
    directory = Path(mkdtemp(dir="/tmp", prefix="boubou-"))
    original = directory.lstat()
    try:
        with ExitStack() as cleanup:
            fd = os.open(directory, os.O_DIRECTORY | os.O_PATH | os.O_NOFOLLOW)
            cleanup.callback(os.close, fd)
            if not os.path.samestat(original, os.fstat(fd)):
                raise ModelError("Could not start the packaged language model.")
            pinned = Path(f"/proc/self/fd/{fd}")
            cleanup.callback((pinned / "model.sock").unlink, missing_ok=True)
            yield pinned
    finally:
        # A failed bind can outlive the original name. Remove only our empty
        # directory, including when opening it failed.
        if os.path.samestat(original, directory.lstat()):
            directory.rmdir()


def bind_model(model, ready, stack):
    with socket_directory() as directory:
        env = {k: os.environ[k] for k in ("CUDA_VISIBLE_DEVICES", "CUDA_DEVICE_ORDER") if k in os.environ}
        env["LD_LIBRARY_PATH"] = str(Path(sysconfig.get_paths()["purelib"], "nvidia/cu13/lib"))
        # Without HOME, the driver would not keep the GPU code that it compiles.
        env["CUDA_CACHE_PATH"] = os.environ.get("CUDA_CACHE_PATH") or str(Path.home() / ".nv/ComputeCache")
        # By default the server keeps up to 8 GB of old prompts in RAM. Ordinary conversations are as fast without them.
        # Keep the worker's reservation until the model exits, even if the runner dies first.
        memory = os.environ.get("BOUBOU_MEMORY_FD")
        server = subprocess.Popen(
            [sys.executable, "-I", "-B", "-S", "-c", START_MODEL, str(os.getpid()),
             voice.RUNNER / "llama-b11960/llama-server", "-m", model, "--alias", "qwen", "--host", "model.sock",
             "-ngl", "999", "-c", str(CONTEXT_TOKENS), "-np", "1", "-fa", "on", "--reasoning", "off",
             "--cache-ram", "0", "--no-mmproj", "--no-webui", "--offline", "--log-disable"],
            pass_fds=(int(memory),) if memory is not None else (),
            cwd=directory, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        stack.callback(stop_model, server)

        # A per-read timeout alone cannot bound trickling health or warm-up replies.
        def deadline():
            if not ready.wait(START_TIMEOUT):
                server.kill()

        watch = threading.Thread(target=deadline, daemon=True)
        watch.start()
        stack.callback(watch.join)
        stack.callback(ready.set)

        # Pin the socket inode. Drop the name and directory before probing,
        # even if the runner will be killed while the model is still loading.
        while server.poll() is None:
            try:
                fd = os.open(directory / "model.sock", os.O_PATH | os.O_NOFOLLOW)
            except FileNotFoundError:
                time.sleep(0.1)
                continue
            stack.callback(os.close, fd)
            return f"/proc/self/fd/{fd}", server
        raise ModelError("Could not start the packaged language model.")


@contextmanager
def model_socket(model, warmed=None):
    """Serve the verified GGUF on a socket owned by this launch."""
    with ExitStack() as stack:
        try:
            ready = warmed or threading.Event()
            address, server = bind_model(model, ready, stack)
            ready_socket(server, address)
            if warmed is None:
                ready.set()
        except Exception:
            raise ModelError("Could not start the packaged language model.") from None
        yield address, server


@contextmanager
def llama_server(model, warmed=None):
    import httpcore2
    import httpx2

    class Backend(httpcore2.NetworkBackend):
        def connect_unix_socket(self, *args, **kwargs):
            # A request already inside connect can outlive close() and see a
            # recycled descriptor number. Authenticate the actual connection.
            stream = httpcore2.SyncBackend().connect_unix_socket(*args, **kwargs)
            if not model_peer(stream.get_extra_info("socket"), server):
                stream.close()
                raise httpcore2.ConnectError("The packaged language model stopped.")
            return stream

    class Transport(httpx2.HTTPTransport):
        def __init__(self):
            # HTTPX2 2.16.0 exposes uds but not httpcore2's network_backend.
            self._pool = httpcore2.ConnectionPool(uds=address, network_backend=Backend())

    with model_socket(model, warmed) as (address, server), httpx2.Client(
        transport=Transport(), trust_env=False, follow_redirects=False,
    ) as http:
        yield http, server


@contextmanager
def private_request():
    # SDK debug logs can contain entire prompts, headers and socket paths.
    # Suppress only this synchronous request, even if it outlives the runner.
    sender = threading.current_thread()

    def other_thread(record):
        return threading.current_thread() is not sender

    with ExitStack() as stack:
        for name in ("openai._base_client", "openai._response", "httpx2", "httpcore2.connection", "httpcore2.http11"):
            logger = logging.getLogger(name)
            logger.addFilter(other_thread)
            stack.callback(logger.removeFilter, other_thread)
        yield


@contextmanager
def local_model(model, work=None):
    """Bind the LLM client before the handler captures it for summaries and warm-up."""
    from unittest.mock import patch

    from openai import OpenAI
    from openai.types.chat import ChatCompletion
    from openai.types.responses import Response
    from speech_to_speech.LLM import base_openai_compatible_language_model as llm

    create, handler = llm.OpenAI, llm.BaseOpenAICompatibleHandler
    for owner, name in ((llm, "_StreamInterrupted"), (handler, "_turn_is_cancelled"), (handler, "_streaming_client"),
                        (handler, "_iter_stream_chunks_interruptibly"), (handler, "_send_warmup")):
        if not hasattr(owner, name):
            raise ModelError(f"The runner's {name} changed.")
    http = server = context = None
    warmed = threading.Event()

    def valid_warmup(reply):
        # The SDK builds typed responses even when required fields are missing.
        # The pinned handlers ask for a text greeting of at most 64 tokens and discard the result.
        if getattr(reply, "error", None) is not None:
            return False
        if isinstance(reply, Response):
            cut = (reply.status == "incomplete" and reply.incomplete_details is not None
                   and reply.incomplete_details.reason == "max_output_tokens")
            return (reply.status == "completed" or cut) and any(
                item.type == "message" and item.role == "assistant" and item.status in ("completed", reply.status)
                and any(part.type == "output_text" and part.text.strip() for part in item.content)
                for item in reply.output
            )
        if isinstance(reply, ChatCompletion):
            choice, = reply.choices
            return (choice.finish_reason in ("stop", "length") and choice.message.role == "assistant"
                    and bool(choice.message.content.strip()))
        return False

    def trace(connected, event, details):
        voice.actions.follow_connection(connected, event, details)
        # httpcore2 2.16.0 logs these details after the trace callback. A bad
        # chunk can put raw bytes in the exception long after request() returns.
        if "exception" in details:
            details["exception"] = type(details["exception"]).__name__

    class Client(OpenAI):
        private_model_error = "The packaged language model request failed."
        # Every copy reads OPENAI_CUSTOM_HEADERS again. They can hold a key for the user's own provider.
        _custom_headers = property(lambda client: {}, lambda client, headers: None)

        def _prepare_request(self, request):
            # The SDK calls this before every send, including retries on copies.
            if http.is_closed or server.poll() is not None:
                raise ModelError(self.private_model_error)
            super()._prepare_request(request)
            # A cancel shuts down the socket of one request. Never share it with the next request.
            request.headers["Connection"] = "close"
            request.extensions["trace"] = partial(trace, request.extensions.get("boubou_connected"))

        def request(self, *args, **kwargs):
            try:
                with private_request():
                    reply = super().request(*args, **kwargs)
                if not warmed.is_set():
                    if server.poll() is not None or not valid_warmup(reply):
                        raise ModelError("The packaged language model did not warm up.")
                    warmed.set()
                return reply
            except ModelError:
                raise
            except Exception:
                # The SDK includes the response body in status errors.
                raise ModelError(self.private_model_error) from None

        def count_tokens(self, **request):
            """Count a Responses request as the server renders it for generation."""
            client = self.with_options(max_retries=0, timeout=voice.COUNT_SECONDS)
            client._prepare_request = self._prepare_request  # A cancel ends this request too.
            reply = client.responses.input_tokens.count(**request)
            tokens = getattr(reply, "input_tokens", None)
            if type(tokens) is not int or tokens < 0:
                raise ModelError(self.private_model_error)
            return tokens

        def context_tokens(self):
            """The slot's context as the server reports it, read once. Otherwise the launch value."""
            nonlocal context
            if context is None:
                context = CONTEXT_TOKENS
                try:
                    with private_request():
                        props = http.get("http://localhost/props", timeout=voice.COUNT_SECONDS).json()
                    size = props["default_generation_settings"]["n_ctx"]
                    if type(size) is int and size > 0:
                        context = size
                except Exception:
                    pass  # Keep the launch value.
            return context

    with ExitStack() as stack:
        def client(*, base_url, api_key, http_client):
            nonlocal http, server
            if base_url != MODEL_URL:
                # The SDK refuses an empty key. Like upstream for local servers, send a placeholder.
                return create(base_url=base_url, api_key=api_key or "none", http_client=http_client)
            http_client.close()
            if http is None:
                http, server = stack.enter_context(llama_server(model, warmed))
            else:
                # The pool builds and warms each handler in turn before serving.
                warmed.clear()
            # The SDK's with_options() copies reuse this HTTP client. Explicit
            # values keep ambient provider credentials out of every copy.
            return Client(http_client=http, base_url="http://localhost/v1", api_key="none", admin_api_key="",
                          organization="", project="", webhook_secret="")

        # Upstream streams and warms up through a second, asynchronous client. The private socket, its
        # checks and the cancel belong to the one above, so use that for everything.
        def stream_chunks(model, request, turn, *, abandoned=None):
            def check():
                # A stream that only ended here would look like a complete reply.
                if model.stop_event.is_set() or model._turn_is_cancelled(turn) or (abandoned and abandoned()):
                    raise llm._StreamInterrupted

            check()
            with request() as response:
                for chunk in response:
                    check()
                    yield chunk
                check()

        def warm_up(model, send):
            send(model.client.with_options(max_retries=llm.WARMUP_MAX_RETRIES))

        run_handler = handler.run

        def run(model):
            # The pipeline runs its handlers once all of them are ready. It sets stop_event before it lets the
            # model go, so a failed start or a normal end is not taken for a lost model.
            if server is not None:
                threading.Thread(target=watch_model, args=(server, model.stop_event, work), daemon=True).start()
            run_handler(model)

        with patch.object(llm, "OpenAI", client), \
                patch.multiple(handler, run=run, _streaming_client=lambda model: model.client,
                               _iter_stream_chunks_interruptibly=stream_chunks, _send_warmup=warm_up):
            yield


def warm_librosa():
    # MMS calls librosa.resample for every reply. Its first call compiles for about nine
    # seconds, so compile it while the models load rather than during the first reply.
    import librosa
    import numpy

    librosa.resample(numpy.zeros(1600, numpy.float32), orig_sr=16000, target_sr=voice.SPEECH_RATE)


def arguments(model_id, cache, manifest, work):
    cache = Path(cache).resolve()
    # Upstream's CUDA loaders find Parakeet and Kokoro by repository name. A private Hub cache names
    # each pinned snapshot as the current revision, so they load offline and the verified cache stays as is.
    hub = work / "hub"
    owned = []
    for entry in json.loads(Path(manifest).read_text()):
        parts = Path(entry["path"]).parts
        if model_id not in entry["profiles"] or parts[0] != "hub":
            continue
        snapshot = cache.joinpath(*parts[:4])
        link = hub.joinpath(*parts[1:4])
        if not link.exists():
            link.parent.mkdir(parents=True, exist_ok=True)
            link.symlink_to(snapshot, target_is_directory=True)
            (hub / parts[1] / "refs").mkdir(exist_ok=True)
            (hub / parts[1] / "refs/main").write_text(parts[3])
        if parts[1] == LLM and parts[-1].endswith(".gguf"):
            model = cache / entry["path"]
        if parts[1] in (PARAKEET, LLM):
            continue
        if parts[4:] == ("config.json",):
            owned.append(str(snapshot))
        elif parts[4:] == ("asset", "gpt", "config.json"):
            # Keep ChatTTS's working directory temporary, so nothing is written into the verified snapshot.
            (work / "asset").symlink_to(cache.joinpath(*parts[:5]), target_is_directory=True)
            owned.append(str(work))
        elif parts[-2] == "embeddings":
            owned.append(str(cache / entry["path"]))
    (tts,) = owned
    family = model_id.split(":")[0]
    if family == "mms-tts":
        threading.Thread(target=warm_librosa, daemon=True).start()
    os.environ.update({
        "HF_HOME": str(work / "hf"),
        "HF_HUB_CACHE": str(hub),
        "HF_HUB_OFFLINE": "1",
        "HF_HUB_DISABLE_TELEMETRY": "1",
        "NLTK_DATA": str(voice.RUNNER / "nltk_data"),
    })
    return [
        "--vad", "silero", "--smart_turn_model_path", str(cache / "smart-turn/smart-turn-v3.2-cpu.onnx"),
        "--stt", "parakeet-tdt", "--parakeet_tdt_device", "cuda",
        "--llm_backend", "responses-api", "--model_name", "qwen",
        "--responses_api_base_url", MODEL_URL, "--responses_api_api_key", "",
        "--stream_batch_sentences", "1",
        *TTS[family](tts),
    ], local_models(model, cache, work)


def remove_crashed(root, prefix, patience=math.inf):
    """Delete the folders in `root` whose owner was killed. One that cannot be deleted stays. `patience` is
    how long to keep a folder without a lock, which can still be in use."""
    for folder in root.glob(prefix + "*"):
        with suppress(OSError), ExitStack() as opened:
            # This refuses files and links.
            directory = os.open(folder, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
            opened.callback(os.close, directory)
            try:
                lock = os.open("lock", os.O_RDWR | os.O_NOFOLLOW, dir_fd=directory)
            except FileNotFoundError:
                # An older version made it, or its owner has yet to lock it.
                if time.time() - os.fstat(directory).st_mtime < patience:
                    continue
            else:
                opened.callback(os.close, lock)
                # The kernel holds this lock until the owner ends, even by SIGKILL.
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            shutil.rmtree(folder, ignore_errors=True)


@contextmanager
def locked_folder(prefix, root=None, patience=math.inf):
    """Yield a new temporary folder after remove_crashed(). A lock shows other starts that this process uses it."""
    root = root or Path(gettempdir())
    remove_crashed(root, prefix, patience)
    with TemporaryDirectory(prefix=prefix, dir=root) as work, open(Path(work, "lock.new"), "w") as lock:
        # Lock before the rename, so that no other start finds "lock" free. On a file system
        # without locks, the folder gets no "lock".
        with suppress(OSError):
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            os.rename(lock.name, Path(work, "lock"))
        yield work


# A service can run for months, so its folder without a lock always stays.
run = partial(voice.run, prepare=arguments, folder=locked_folder)


PARAKEET_LOADING = "boubou-parakeet-"


def parakeet_folder(root):
    """A folder in the cache for the unpacked weights, which can be larger than /tmp."""
    # The launcher stops a load after an hour at most, so after that nobody uses a folder without a lock.
    return locked_folder(PARAKEET_LOADING, root, patience=3600)


def give_back_load_memory():
    """Return the more than 2 GiB that a finished Parakeet load freed, but glibc would keep, to the system."""
    # Lower malloc thresholds do so too, but make recognition on a CPU about 1.5 times as slow.
    # Other C libraries lack this call.
    with suppress(AttributeError):
        ctypes.CDLL(None).malloc_trim(0)


@contextmanager
def parakeet_in_cache(root):
    """Make the pinned Parakeet loader unpack its weights in a parakeet_folder and give back the memory it needed."""
    import nano_parakeet
    from nano_parakeet import _loader
    from unittest.mock import patch

    load = nano_parakeet.load_nemo_state_dict
    from_pretrained = nano_parakeet.from_pretrained

    def unpack(*args, **kwargs):
        # Other threads may use tempfile during the load, so change it only for the loader's module.
        with parakeet_folder(root) as work, \
                patch.object(_loader, "tempfile", SimpleNamespace(mkdtemp=partial(mkdtemp, dir=work))):
            return load(*args, **kwargs)

    def load_model(*args, **kwargs):
        model = from_pretrained(*args, **kwargs)
        # The loader holds a copy of the weights in RAM until it returns.
        give_back_load_memory()
        return model

    # The pinned handler imports from_pretrained when it loads the model.
    with patch.object(nano_parakeet, "load_nemo_state_dict", unpack), \
            patch.object(nano_parakeet, "from_pretrained", load_model):
        yield


@contextmanager
def local_models(model, root, work):
    with parakeet_in_cache(root), local_model(model, work):
        yield


def serve_transcription(cache, relative):
    """Serve the verified Parakeet asset on the inherited private listener."""
    import signal
    import stat
    import tempfile
    from unittest.mock import patch

    model_id = "nvidia/parakeet-tdt-0.6b-v3"
    filename = "parakeet-tdt-0.6b-v3.nemo"
    expected = ("hub/models--nvidia--parakeet-tdt-0.6b-v3/snapshots/"
                "541d1f99c6b0c3cd0b11a95167540bb8edefd82b/" + filename)
    listener, key = voice.private_channel()
    with listener:
        previous = signal.signal(signal.SIGTERM, lambda number, frame: sys.exit(128 + number))
        try:
            if relative != expected:
                raise ValueError("Invalid Parakeet file path")
            root = Path(cache).resolve(strict=True)
            source = (root / relative).resolve(strict=True)
            if not source.is_relative_to(root):
                raise ValueError("Parakeet file escapes cache")
            with os.fdopen(os.open(source, os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW), "rb") as weights:
                if not stat.S_ISREG(os.fstat(weights.fileno()).st_mode):
                    raise ValueError("Parakeet file is not regular")
                with voice.exit_on_term():
                    import nano_parakeet
                    import torch
                    import uvicorn

                def local_file(*, repo_id, filename):
                    if repo_id != model_id or filename != "parakeet-tdt-0.6b-v3.nemo":
                        raise ValueError("Unexpected Parakeet asset")
                    return weights

                torch.set_num_threads(2)
                with parakeet_folder(root) as work:
                    previous_tempdir = tempfile.tempdir
                    try:
                        tempfile.tempdir = work
                        with patch.object(nano_parakeet, "hf_hub_download", side_effect=local_file):
                            model = nano_parakeet.from_pretrained(model_id, device="cpu")
                    finally:
                        tempfile.tempdir = previous_tempdir

            give_back_load_memory()

            find_speech = voice.speech_finder()

            def recognize(samples, left):
                def read(part):
                    if left.is_set():
                        raise voice.Abandoned
                    return voice.read_parakeet(model, part)

                texts = []
                for part in voice.split_at_pauses(samples):
                    text, words = read(part)
                    texts.append(voice.add_skipped_speech(
                        part, text, words, find_speech, lambda skipped: read(skipped)[0]))
                return " ".join(filter(None, texts)), None

            with voice.exit_on_term():
                app = voice._private_transcription_app(key, recognize)
            uvicorn.Server(uvicorn.Config(app, log_level="warning")).run(sockets=[listener])
        finally:
            signal.signal(signal.SIGTERM, previous)


def main(args):
    if args and args[0] == "serve-transcription":
        if len(args) != 3:
            raise ValueError("Expected cache and one Parakeet file")
        serve_transcription(args[1], args[2])
    else:
        run("serve", *args)


if __name__ == "__main__":
    # Boubou owns the microphone and speakers; the pipeline serves the Realtime API on loopback.
    try:
        main(sys.argv[1:])
    except ModelError as error:
        sys.exit(str(error))
