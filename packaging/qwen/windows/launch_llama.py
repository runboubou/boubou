"""Supervise the private Windows T1 llama.cpp server for one session."""

import json
import os
import re
import secrets
import socket
import subprocess
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack, closing, contextmanager, suppress
from dataclasses import dataclass
from http.client import HTTPConnection, HTTPException
from tempfile import TemporaryDirectory

import build_llama
import cuda_device
import qwen

T1 = (
    "--parallel", "1", "--ctx-size", "8192", "--batch-size", "256", "--ubatch-size", "128",
    "--threads", "4", "--threads-batch", "4", "--fit", "off", "--device", "CUDA0", "-ngl", "all",
    "--flash-attn", "on", "--reasoning", "off", "--no-mmproj", "--no-repack", "--no-warmup",
    "--cache-ram", "0", "--ctx-checkpoints", "0",
)
STARTUP_TIMEOUT = 120
PROBE_TIMEOUT = 5


@dataclass(frozen=True, repr=False)
class Server:
    base_url: str
    api_key: str
    process: subprocess.Popen


def _startup_port(stream):
    # b11960's "offloaded" count reflects the requested layers. Check the
    # selected device and its allocated model buffer independently.
    found = selected = full = allocated = mapped = loaded = False
    while raw := stream.readline(65536):
        if not raw.endswith(b"\n"):
            break
        line = raw.rstrip(b"\r\n")
        if line.startswith(b"ggml_cuda_init:"):
            if found or not re.fullmatch(rb"ggml_cuda_init: found 1 CUDA devices \(Total VRAM: [1-9]\d* MiB\):", line):
                break
            found = True
        elif line.startswith(b"  Device ") and not line.startswith(b"  Device 0: "):
            break
        elif line.startswith(b"llama_prepare_model_devices:"):
            device = rb"llama_prepare_model_devices: using device CUDA0 \(.+\) \([^)]+\) - \d+ MiB free"
            if selected or not re.fullmatch(device, line):
                break
            selected = True
        elif line.startswith(b"load_tensors: offloaded"):
            if full or line != b"load_tensors: offloaded 33/33 layers to GPU":
                break
            full = True
        elif line.startswith(b"load_tensors: offloading"):
            # b11960 caps this preliminary count at 32 before subtracting the output.
            if line not in (b"load_tensors: offloading output layer to GPU",
                            b"load_tensors: offloading 31 repeating layers to GPU"):
                break
        elif line.startswith(b"load_tensors:") and b"model buffer size" in line:
            # The input embedding stays on CPU. The tied output gets its own
            # GPU copy, so CUDA must hold at least the pinned GGUF payload.
            if not mapped and re.fullmatch(rb"load_tensors: +CPU_Mapped model buffer size = +497\.31 MiB", line):
                mapped = True
                continue
            size = re.fullmatch(rb"load_tensors: +CUDA0 model buffer size = +(\d{1,8}\.\d\d) MiB", line)
            if allocated or not size or float(size[1]) < 2603.50:
                break
            allocated = True
        elif line == b"srv  server_run_i: model loaded":
            if loaded or not (found and selected and full and allocated):
                break
            loaded = True
        elif line.startswith(b"srv  server_on_li:"):
            address = re.fullmatch(rb"srv  server_on_li: listening on http://127\.0\.0\.1:([1-9]\d{0,4})", line)
            if loaded and address and int(address[1]) <= 65535:
                return int(address[1])
            break
    raise RuntimeError("Could not confirm full Windows T1 offload to CUDA0")


def _drain(stream):
    while stream.read(65536):
        pass


def _response(conn):
    with conn.getresponse() as response:
        if response.length is None or not 0 < response.length <= 65536:
            raise ValueError
        return response.status, response.read()


def _ready(process, port, key, workers):
    # /health is public. HTTPConnection goes straight to the child and never
    # follows redirects. Only send the key after checking the access control.
    deadline = time.monotonic() + PROBE_TIMEOUT
    for token in (None, "wrong", key):
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise TimeoutError
        with closing(HTTPConnection("127.0.0.1", port, timeout=remaining)) as conn:
            # b11960 closes each 401 connection. Check the owner after connecting
            # in case the child exited and another process took the port.
            conn.set_debuglevel(0)
            conn.connect()
            if process.poll() is not None:
                return False
            sock = conn.sock
            headers = {"Authorization": f"Bearer {token}"} if token else {}
            conn.request("GET", "/props", headers=headers)
            read = workers.submit(_response, conn)
            try:
                status, body = read.result(timeout=deadline - time.monotonic())
            finally:
                # Socket timeouts alone reset with every byte of a slow header.
                if not read.done():
                    with suppress(OSError):
                        sock.shutdown(socket.SHUT_RDWR)
            if status != (200 if token == key else 401):
                return False
    props = json.loads(body)
    slots, context = props["total_slots"], props["default_generation_settings"]["n_ctx"]
    return (props["model_alias"] == "qwen" and props["ui"] is False
            and type(slots) is int and slots == 1 and type(context) is int and context == 8192)


@contextmanager
def launch(server_dir, model_dir, *, luid, node):
    """Yield the authenticated Responses base URL, key and live child until context exit."""
    with ExitStack() as cleanup:
        try:
            root = build_llama.verify(os.path.abspath(server_dir))
            model = qwen.verify(os.path.abspath(model_dir))
            gpu = cuda_device.cuda_uuid(luid, node)
            work = cleanup.enter_context(TemporaryDirectory())
            workers = cleanup.enter_context(ThreadPoolExecutor(max_workers=2))
            key = secrets.token_hex(32)
            # b11960 reads both system and user config files before CLI options.
            env = {"SystemRoot": os.environ["SystemRoot"], "PATH": "", "APPDATA": work, "PROGRAMDATA": work,
                   "TEMP": work, "TMP": work, "CUDA_VISIBLE_DEVICES": gpu, "LLAMA_API_KEY": key}
            # --device initializes CUDA during option parsing. Enable placement traces first.
            process = subprocess.Popen(
                [root / "llama-server.exe", "-lv", "4", "--no-log-prefix", "--no-log-timestamps", "--log-colors", "off",
                 "--host", "127.0.0.1", "--port", "0", "--no-webui", "--no-slots", "--offline",
                 "--model", model, "--alias", "qwen", *T1],
                cwd=root, env=env, creationflags=subprocess.CREATE_NO_WINDOW,
                stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
            )
        except (OSError, ValueError, TypeError, KeyError, AttributeError, subprocess.SubprocessError):
            raise RuntimeError("Could not start the verified Windows T1 server on the selected GPU") from None

        cleanup.callback(process.stdout.close)
        cleanup.callback(process.wait)
        cleanup.callback(process.kill)
        try:
            port = workers.submit(_startup_port, process.stdout).result(timeout=STARTUP_TIMEOUT)
            workers.submit(_drain, process.stdout)
            if not _ready(process, port, key, workers) or process.poll() is not None:
                raise RuntimeError("Windows T1 server failed the authenticated startup check")
        except TimeoutError:
            raise RuntimeError("Windows T1 server startup timed out") from None
        except (OSError, HTTPException, ValueError, TypeError, KeyError, RecursionError):
            raise RuntimeError("Windows T1 server failed the startup check") from None
        yield Server(f"http://127.0.0.1:{port}/v1", key, process)
