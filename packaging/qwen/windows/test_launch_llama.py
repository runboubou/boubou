"""Check Windows T1 placement without a model."""

import io
import unittest

import launch_llama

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


class PlacementTest(unittest.TestCase):
    def test_require_the_selected_device_layers_buffer_and_own_listener(self):
        def port(report):
            return launch_llama._startup_port(io.BytesIO(report.replace("\n", "\r\n").encode()))

        self.assertEqual(port(REPORT), 12345)
        self.assertEqual(port(REPORT.replace("2603.50", "2603.51")), 12345)
        for old, new in (
            ("found 1", "found 2"), ("found 1", "found 0"), ("using device CUDA0", "using device CUDA1"),
            ("31 repeating", "0 repeating"), ("output layer to GPU", "output layer to CPU"),
            ("33/33", "32/33"), ("33/33", "1/1"), ("33/33", "0/0"), ("CUDA0 model", "CUDA1 model"),
            ("2603.50", "2603.49"), ("2603.50", "0.00"), ("2603.50", "nan"), ("497.31", "900.10"),
            ("127.0.0.1", "0.0.0.0"), ("12345", "0"), ("12345", "65536"), ("12345", "12345/"),
            ("srv  server_on_li", "other"), ("model loaded", "loading model"),
        ):
            with self.subTest(old=old, new=new), self.assertRaises(RuntimeError):
                port(REPORT.replace(old, new))
        for marker in ("ggml_cuda_init", "using device", "offloaded", "CUDA0 model", "model loaded", "listening"):
            line = next(line for line in REPORT.splitlines(keepends=True) if marker in line)
            with self.subTest(missing=marker), self.assertRaises(RuntimeError):
                port(REPORT.replace(line, ""))
            with self.subTest(duplicate=marker), self.assertRaises(RuntimeError):
                port(line + REPORT)
        for extra in (
            "  Device 1: other\n", "llama_prepare_model_devices: using device CPU\n",
            "load_tensors: offloaded 1/33 layers to GPU\n", "ggml_cuda_init: emulating 2 devices\n", "a" * 65536 + "\n",
        ):
            with self.subTest(extra=extra[:50]), self.assertRaises(RuntimeError):
                port(extra + REPORT)
