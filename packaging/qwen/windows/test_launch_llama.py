"""Exercise the Windows launcher with a tiny child and a real loopback socket."""

import hashlib
import io
import os
import subprocess
import sys
import traceback
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from tempfile import TemporaryDirectory
from threading import Event
from unittest.mock import patch

import build_llama
import check_llama
import launch_llama
import qwen

REPORT = """ggml_cuda_init: found 1 CUDA devices (Total VRAM: 8192 MiB):
  Device 0: Example, compute capability 8.6, VMM: yes, VRAM: 8192 MiB
llama_prepare_model_devices: using device CUDA0 (Example) (0000:01:00.0) - 7000 MiB free
load_tensors: offloading output layer to GPU
load_tensors: offloading 31 repeating layers to GPU
load_tensors: offloaded 33/33 layers to GPU
load_tensors:   CPU_Mapped model buffer size =   497.31 MiB
load_tensors:        CUDA0 model buffer size =  2603.50 MiB
srv  server_run_i: model loaded
srv  server_on_li: listening on http://127.0.0.1:12345
"""

# Emulate b11960's public health route and protected /props, closing each 401.
CHILD = r"""
import json, os, sys, time
from http.server import BaseHTTPRequestHandler, HTTPServer

mode, report = sys.argv[1:]
key = os.environ["LLAMA_API_KEY"]
print("private output " + key, file=sys.stderr)
if mode == "exit":
    os.close(1)
    os.close(2)
    time.sleep(0.3)
    os._exit(7)
if mode == "silent":
    time.sleep(30)

class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        auth = self.headers.get("Authorization")
        status = 200 if auth == "Bearer " + key else 401
        if self.path != "/props" or mode == "open" or (mode == "any" and auth):
            status = 200
        elif mode == "reject":
            status = 401
        elif mode == "redirect" and status == 200:
            status = 302
        elif mode == "slow":
            for byte in b"HTTP/1.1 200 OK\r\n":
                self.wfile.write(bytes([byte]))
                time.sleep(0.1)
        body = json.dumps(dict(model_alias="other" if mode == "other" else "qwen", total_slots=1,
                               default_generation_settings=dict(n_ctx=8192), ui=False)).encode()
        if mode == "large":
            body += b" " * 65536
        if mode == "malformed":
            body = key.encode()
        self.send_response(status)
        if status == 302:
            self.send_header("Location", "/health")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

server = HTTPServer(("127.0.0.1", 0), Handler)
print(report.replace("12345", str(server.server_port)), end="")
sys.stderr.buffer.write(b"!" * 524288)
server.serve_forever()
"""


class PlacementTest(unittest.TestCase):
    def test_require_the_selected_device_layers_buffer_and_own_listener(self):
        def port(report):
            return launch_llama._startup_port(io.BytesIO(report.replace("\n", "\r\n").encode()))

        self.assertEqual(port(REPORT), 12345)
        self.assertEqual(port(REPORT.replace("2603.50", "2603.51")), 12345)
        # b11960 can repeat the name in a tensor-core performance warning.
        warning = ("The following devices will have suboptimal performance due to a lack of tensor cores:\n"
                   "  Device 0: Example\n")
        self.assertEqual(port(REPORT.replace("llama_prepare", warning + "llama_prepare")), 12345)
        cpu, gpu = (line for line in REPORT.splitlines(keepends=True) if "model buffer size" in line)
        self.assertEqual(port(REPORT.replace(cpu + gpu, gpu + cpu)), 12345)
        for old, new in (
            ("found 1", "found 2"), ("found 1", "found 0"), ("using device CUDA0", "using device CUDA1"),
            ("Device 0: Example", "Device 0: Other"), ("Total VRAM: 8192", "Total VRAM: 16384"),
            ("2603.50", "8193.00"),
            ("31 repeating", "0 repeating"), ("output layer to GPU", "output layer to CPU"),
            ("33/33", "32/33"), ("33/33", "1/1"), ("33/33", "0/0"), ("CUDA0 model", "CUDA1 model"),
            ("2603.50", "2603.49"), ("2603.50", "0.00"), ("2603.50", "nan"), ("497.31", "900.10"),
            ("127.0.0.1", "0.0.0.0"), ("12345", "0"), ("12345", "65536"), ("12345", "12345/"),
            ("srv  server_on_li", "other"), ("model loaded", "loading model"),
        ):
            with self.subTest(old=old, new=new), self.assertRaises(RuntimeError):
                port(REPORT.replace(old, new))
        for line in REPORT.splitlines(keepends=True):
            with self.subTest(missing=line), self.assertRaises(RuntimeError):
                port(REPORT.replace(line, ""))
            with self.subTest(duplicate=line), self.assertRaises(RuntimeError):
                port(line + REPORT)
        for extra in (
            "  Device 1: other\n", "llama_prepare_model_devices: using device CPU\n",
            "warning: no usable GPU found, --gpu-layers option will be ignored\n",
            "load_tensors: layer   0 assigned to device CPU, is_swa = 0\n",
            "load_tensors: offloaded 1/33 layers to GPU\n", "ggml_cuda_init: emulating 2 devices\n", "a" * 65536 + "\n",
        ):
            with self.subTest(extra=extra[:50]), self.assertRaises(RuntimeError):
                port(extra + REPORT)


class LaunchTest(unittest.TestCase):
    def setUp(self):
        root = Path(self.enterContext(TemporaryDirectory()))
        self.server = root / "Moved 推理"
        self.model = root / "Moved 模型"
        self.server.mkdir()
        self.model.mkdir()
        self.exe = self.server / "llama-server.exe"
        self.gguf = self.model / qwen.NAME
        self.exe.write_bytes(b"fixture")
        self.gguf.write_bytes(b"test")
        self.enterContext(patch.multiple(qwen, SIZE=4, SHA256=hashlib.sha256(b"test").hexdigest()))
        self.enterContext(patch.dict(os.environ, LLAMA_API_KEY="external", LLAMA_ARG_HOST="0.0.0.0",
                                     GGML_BACKEND_PATH="other", HTTP_PROXY="http://127.0.0.1:1", NO_PROXY="",
                                     CUDA_CACHE_PATH="kept"))
        os.environ.setdefault("SystemRoot", "Windows")
        self.gpu = self.enterContext(patch("cuda_device.cuda_uuid", return_value="GPU-fixture"))
        if os.name != "nt":
            self.enterContext(patch("subprocess.CREATE_NO_WINDOW", 0x08000000, create=True))
        self.mode = "ok"
        self.report = REPORT
        popen = subprocess.Popen

        def spawn(command, **options):
            self.assertEqual(options["creationflags"], 0x08000000)
            if os.name != "nt":
                options.pop("creationflags")
            self.child = popen([sys.executable, "-I", "-B", "-u", "-c", CHILD, self.mode, self.report], **options)
            return self.child

        self.spawn = self.enterContext(patch("subprocess.Popen", side_effect=spawn))
        self.enterContext(patch("launch_llama.STARTUP_TIMEOUT", 10))

    def launch(self):
        return launch_llama.launch(self.server, self.model, luid=1234, node=2)

    def assert_reaped(self):
        self.assertIsNotNone(self.child.returncode)
        self.assertTrue(self.child.stdout.closed)
        self.assertFalse(Path(self.spawn.call_args.kwargs["env"]["TEMP"]).exists())

    def test_private_launch_and_fresh_session(self):
        before = dict(os.environ)
        keys = set()
        for _ in range(2):
            with self.launch() as server:
                self.assertIs(server.process, self.child)
                self.assertIsNone(server.process.poll())
                self.assertRegex(server.base_url, r"^http://127\.0\.0\.1:[0-9]+/v1$")
                command = self.spawn.call_args.args[0]
                options = self.spawn.call_args.kwargs
                self.assertEqual(command[0], self.exe)
                self.assertEqual(options["cwd"], self.server)
                self.assertEqual(options["stdin"], subprocess.DEVNULL)
                self.assertEqual(command[1:], [
                    "-lv", "4", "--no-log-prefix", "--no-log-timestamps", "--log-colors", "off",
                    "--host", "127.0.0.1", "--port", "0", "--no-webui", "--no-slots", "--offline",
                    "--model", self.gguf, "--alias", "qwen", "--parallel", "1", "--ctx-size", "8192",
                    "--batch-size", "256", "--ubatch-size", "128", "--threads", "4", "--threads-batch", "4",
                    "--fit", "off", "--device", "CUDA0", "-ngl", "all", "--flash-attn", "on", "--reasoning", "off",
                    "--no-mmproj", "--no-repack", "--no-warmup", "--cache-ram", "0", "--ctx-checkpoints", "0",
                ])
                env = options["env"].copy()
                self.assertTrue(env.pop("LLAMA_API_KEY") == server.api_key != "external")
                self.assertFalse(server.api_key in repr(server) or server.api_key in str(command))
                keys.add(server.api_key)
                work = env["TEMP"]
                self.assertEqual(env, dict(SystemRoot=os.environ["SystemRoot"], PATH="", APPDATA=work,
                                           PROGRAMDATA=work, TEMP=work, TMP=work, CUDA_VISIBLE_DEVICES="GPU-fixture",
                                           CUDA_CACHE_PATH="kept"))
                self.assertEqual(os.environ, before)
            self.assert_reaped()
        self.gpu.assert_called_with(1234, 2)
        self.assertEqual(len(keys), 2)

    def test_reject_a_damaged_model_and_missing_device_before_spawn(self):
        self.gguf.write_bytes(b"TEST")
        with self.assertRaises(RuntimeError):
            with self.launch():
                self.fail("Started with a damaged model")
        self.gguf.write_bytes(b"test")
        self.gpu.side_effect = ValueError("private device")
        with self.assertRaises(RuntimeError):
            with self.launch():
                self.fail("Started without a device")
        self.spawn.assert_not_called()

    def test_conflicting_card_names_stop_before_authentication(self):
        self.report = REPORT.replace("using device CUDA0 (Example)", "using device CUDA0 (Other)")
        with patch.object(launch_llama.HTTPConnection, "connect") as connect, self.assertRaises(RuntimeError):
            with self.launch():
                self.fail("Accepted a different GPU")
        connect.assert_not_called()
        self.spawn.assert_called_once()
        self.assert_reaped()

    def test_lab_check_requires_one_model_and_a_selected_device(self):
        args = [str(self.server), "--model", str(self.model), "--luid", "00000000000004D2", "--node", "2"]
        for invalid in (args[:3], args[:5], args + args[1:3]):
            with redirect_stderr(io.StringIO()) as log, self.assertRaises(SystemExit):
                check_llama.main(invalid)
            self.assertNotIn(str(self.model), log.getvalue())
        with self.assertRaisesRegex(SystemExit, "not the pinned upstream files"):
            check_llama.main(args)
        self.spawn.assert_not_called()
        files = {self.exe.name: (7, hashlib.sha256(b"fixture").hexdigest())}
        with patch.dict(build_llama.FILES, files, clear=True), redirect_stdout(io.StringIO()) as log:
            check_llama.main(args)
        self.gpu.assert_called_once_with(1234, 2)
        self.spawn.assert_called_once()
        self.assertIn("full offload", log.getvalue())
        self.assert_reaped()

    def test_startup_failures_are_private_and_reaped_without_retry(self):
        self.enterContext(patch.object(launch_llama.HTTPConnection, "debuglevel", 1))
        for mode in ("exit", "partial", "open", "any", "reject", "redirect", "other", "large", "malformed"):
            self.mode = mode
            self.report = REPORT.replace("33/33", "1/33") if mode == "partial" else REPORT
            self.spawn.reset_mock()
            log = io.StringIO()
            with (
                self.subTest(mode=mode), redirect_stdout(log), redirect_stderr(log),
                self.assertRaises(RuntimeError) as error,
            ):
                with self.launch():
                    self.fail("Exposed an unverified endpoint")
            self.spawn.assert_called_once()
            self.assert_reaped()
            diagnostic = log.getvalue() + "".join(traceback.format_exception(error.exception))
            key = self.spawn.call_args.kwargs["env"]["LLAMA_API_KEY"]
            for hidden in ("private output", str(self.model), str(self.server), key):
                self.assertFalse(hidden in diagnostic)

    def test_exit_during_final_connect_prevents_sending_key(self):
        connect = launch_llama.HTTPConnection.connect
        connections = 0

        def exit_before_request(conn):
            nonlocal connections
            connect(conn)
            connections += 1
            if connections == 3:
                self.child.kill()
                self.child.wait(timeout=5)
                conn.request = lambda *a, **kw: self.fail("Sent key after child exit")

        with patch.object(launch_llama.HTTPConnection, "connect", exit_before_request), self.assertRaises(RuntimeError):
            with self.launch():
                self.fail("Accepted a dead child")
        self.assertEqual(connections, 3)
        self.assert_reaped()

    def test_worker_failure_after_spawn_reaps_child(self):
        supervision = launch_llama.Supervision(Event())

        def fail(*args):
            self.assertIs(supervision.process, self.child)
            self.assertFalse(supervision.closing.is_set())
            raise RuntimeError("no worker")

        with patch.object(launch_llama.ThreadPoolExecutor, "submit", side_effect=fail):
            launch = launch_llama.launch(self.server, self.model, luid=1234, node=2, _supervision=supervision)
            with self.assertRaisesRegex(RuntimeError, "no worker"), launch:
                self.fail("Exposed an unverified endpoint")
        self.assertTrue(supervision.closing.is_set())
        self.assertIs(supervision.model_stopped, False)
        self.assert_reaped()

    def test_an_exit_during_startup_is_noted_after_the_output_ends(self):
        self.mode = "exit"
        supervision = launch_llama.Supervision(Event())
        with self.assertRaises(RuntimeError):
            with launch_llama.launch(self.server, self.model, luid=1234, node=2, _supervision=supervision):
                self.fail("Exposed an unverified endpoint")
        self.assertIs(supervision.model_stopped, True)
        self.assert_reaped()

    def test_timeout_during_loading_and_slow_headers(self):
        for self.mode, limit in (("silent", "STARTUP_TIMEOUT"), ("slow", "PROBE_TIMEOUT")):
            with (
                self.subTest(mode=self.mode), patch.object(launch_llama, limit, 0.3),
                self.assertRaisesRegex(RuntimeError, "timed out"),
            ):
                with self.launch():
                    self.fail("Waited past the deadline")
            self.assert_reaped()

    def test_caller_interruption_and_unexpected_child_exit(self):
        with self.assertRaises(KeyboardInterrupt):
            with self.launch():
                raise KeyboardInterrupt
        self.assert_reaped()
        supervision = launch_llama.Supervision(Event())
        with launch_llama.launch(self.server, self.model, luid=1234, node=2, _supervision=supervision) as server:
            self.child.kill()
            self.child.wait(timeout=5)
            self.assertIsNotNone(server.process.poll())
        self.assertIs(supervision.model_stopped, True)
        self.assert_reaped()
