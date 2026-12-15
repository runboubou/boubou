"""Exercise Windows llama.cpp packaging with tiny archives and no network."""

import ctypes
import hashlib
import io
import os
import stat
import subprocess
import traceback
import unittest
import zipfile
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from tempfile import TemporaryDirectory
from types import SimpleNamespace
from unittest.mock import Mock, call, patch

import build_llama
import check_llama
import cuda_device

LUID = 0xFEDCBA9800001200
GPU = "GPU-00112200-4455-6677-8899-aabbccddeeff"
VERSION = "version: 0.8.0-dev (build 11960, commit 8642541b2)"


class CudaTest(unittest.TestCase):
    def setUp(self):
        self.enterContext(patch.dict(os.environ, SystemRoot="Windows"))
        os.environ.pop("CUDA_VISIBLE_DEVICES", None)
        # Nonordinal handles, a matching LowPart, and two nodes on one adapter.
        self.cards = {
            84: (LUID ^ (1 << 32), 1 << 31, b"a" * 16),
            17: (LUID, 1, b"b" * 16),
            59: (LUID, 1 << 31, bytes.fromhex("00112200445566778899aabbccddeeff")),
        }

        self.system = Path(Path.cwd().anchor) / "TestOS" / "System32"

        def directory(out, size):
            out.value = str(self.system)
            return len(out.value)

        def write(out, data):
            ctypes.memmove(out, data, len(data))
            return 0

        def luid(out, mask, device):
            adapter, bits, _ = self.cards[device.value]
            write(out, adapter.to_bytes(8, "little"))
            return write(mask, bits.to_bytes(4, "little"))

        self.kernel = SimpleNamespace(GetSystemDirectoryW=Mock(side_effect=directory))
        self.api = {
            "cuInit": Mock(return_value=0),
            "cuDeviceGetCount": Mock(side_effect=lambda out: write(out, len(self.cards).to_bytes(4, "little"))),
            "cuDeviceGet": Mock(side_effect=lambda out, i: write(out, list(self.cards)[i].to_bytes(4, "little"))),
            "cuDeviceGetLuid": Mock(side_effect=luid),
            "cuDeviceGetUuid_v2": Mock(side_effect=lambda out, dev: write(out, self.cards[dev.value][2])),
        }

        def load(name, winmode):
            return self.kernel if name == "kernel32.dll" else SimpleNamespace(**self.api)

        self.load = self.enterContext(patch("ctypes.WinDLL", side_effect=load, create=True))
        self.root = Path.cwd() / "Moved 推理"
        self.cpu = self.root / "ggml-cpu-x64.dll"
        self.stdout = f"Available devices:\n  CUDA0: {GPU} (8192 MiB, 4096 MiB free)\n"
        self.stderr = (
            "I ggml_cuda_init: found 1 CUDA devices (Total VRAM: 8192 MiB):\n"
            f"I   Device 0: {GPU}, compute capability 8.6, VMM: yes, VRAM: 8192 MiB\n"
            f"I load_backend: loaded CUDA backend from {self.root / 'ggml-cuda.dll'}\n"
            f"I load_backend: loaded CPU backend from {self.cpu}\n"
        )

    def test_match_full_luid_and_node_in_either_order(self):
        self.assertEqual(cuda_device.cuda_uuid(LUID, 31), GPU)
        self.load.assert_has_calls([
            call("kernel32.dll", winmode=0x800),
            call(str(self.system / "nvcuda.dll"), winmode=0x800),
        ])
        self.api["cuInit"].assert_called_once_with(0)
        self.cards = dict(reversed(self.cards.items()))
        self.assertEqual(cuda_device.cuda_uuid(LUID, 31), GPU)
        self.assertEqual(cuda_device.cuda_uuid(LUID, 0), "GPU-62626262-6262-6262-6262-626262626262")

    def test_missing_ambiguous_or_invalid_identity(self):
        target = self.cards[59]
        for cards in (
            {}, {17: self.cards[17], 84: self.cards[84]},
            {59: target, 8: (LUID, 1 << 31, b"c" * 16)},
            {59: target, 8: (LUID, 2, target[2])},
            {59: (LUID, 1 << 31, bytes(16))},
            {59: (LUID, (1 << 31) | 1, target[2])},
            {59: (LUID, 0, target[2])}, {59: (0, 1 << 31, target[2])},
        ):
            with self.subTest(cards=cards), self.assertRaises(ValueError):
                self.cards = cards
                cuda_device.cuda_uuid(LUID, 31)

    def test_missing_or_failed_driver_calls(self):
        for name in list(self.api):
            with self.subTest(name=name), patch.dict(self.api):
                del self.api[name]
                with self.assertRaisesRegex(ValueError, "unavailable"):
                    cuda_device.cuda_uuid(LUID, 31)
                self.api[name] = Mock(return_value=1)
                with self.assertRaisesRegex(ValueError, "Could not"):
                    cuda_device.cuda_uuid(LUID, 31)
        for size in (0, 260):
            with patch.object(self.kernel, "GetSystemDirectoryW", return_value=size), self.assertRaises(ValueError):
                cuda_device.cuda_uuid(LUID, 31)
        self.api["cuDeviceGetLuid"].side_effect = OSError(GPU)
        self.load.side_effect = [self.kernel, SimpleNamespace(**self.api), self.kernel, OSError(GPU)]
        for failure in ("call", "load"):
            with self.subTest(failure=failure), self.assertRaisesRegex(ValueError, "unavailable") as error:
                cuda_device.cuda_uuid(LUID, 31)
            self.assertNotIn(GPU, "".join(traceback.format_exception(error.exception)))

    def test_invalid_or_filtered_selection_never_loads_driver(self):
        for luid, node in (
            (None, 0), (0, 0), (-1, 0), (2**64, 0), (True, 0), ("123", 0),
            (LUID, None), (LUID, -1), (LUID, 32), (LUID, False), (LUID, 1.0),
        ):
            with self.subTest(luid=luid, node=node), self.assertRaises(ValueError):
                cuda_device.cuda_uuid(luid, node)
        for value in ("", "0", GPU):
            with patch.dict(os.environ, CUDA_VISIBLE_DEVICES=value), self.assertRaises(ValueError):
                cuda_device.cuda_uuid(LUID, 31)
        self.load.assert_not_called()

    def test_cli_rejects_bad_input_without_echoing_it(self):
        luid = f"{LUID:016X}"
        for args in (
            ["--luid", luid], ["--node", "0"], ["--lu", luid, "--node", "0"],
            ["--luid", luid + "!", "--node", "0"], ["--luid", luid[1:], "--node", "0"],
            ["--luid", luid, "--node", GPU], ["--luid", luid, "--node", "0", "--node", "1"],
            ["--luid", luid, "--node", "0", "--luid", luid], ["--luid=" + luid, "--node", "0", GPU],
        ):
            with self.subTest(args=args), redirect_stderr(io.StringIO()) as log, self.assertRaises(SystemExit):
                check_llama.main(["server", *args])
            self.assertNotIn(luid, log.getvalue())
            self.assertNotIn(GPU, log.getvalue())
        self.load.assert_not_called()

    def test_only_the_two_verified_server_launches_receive_the_uuid(self):
        os.environ.update(CUDA_DEVICE_ORDER="PCI_BUS_ID", GGML_CUDA_DEVICES="4", LLAMA_ARG_DEVICE="CUDA2")
        before = dict(os.environ)
        version = SimpleNamespace(stderr=f"{VERSION}\n{GPU}\n")
        report = SimpleNamespace(stdout=self.stdout, stderr=self.stderr)
        with (
            patch("build_llama.verify", return_value=self.root) as verify,
            patch("subprocess.run", side_effect=[version, report]) as run,
            patch("check_llama.check_libraries") as libraries,
            redirect_stdout(io.StringIO()) as log,
        ):
            check_llama.main([str(self.root), "--luid", f"{LUID:016X}", "--node", "31"])
        self.assertEqual(os.environ, before)
        self.assertNotIn(GPU, log.getvalue())
        self.assertNotIn(f"{LUID:016X}", log.getvalue())
        self.assertIn("CUDA0", log.getvalue())
        self.assertEqual(verify.call_count, 2)
        libraries.assert_called_once_with(self.root, self.cpu)
        self.assertEqual([c.args[0][-1] for c in run.call_args_list], ["--version", "--list-devices"])
        for launch in run.call_args_list:
            self.assertEqual(launch.args[0][0], self.root / "llama-server.exe")
            self.assertNotIn(GPU, str(launch.args))
            self.assertEqual(launch.kwargs["cwd"], self.root)
            env = launch.kwargs["env"]
            self.assertEqual(env["CUDA_VISIBLE_DEVICES"], GPU)
            self.assertEqual(env["PATH"], "")
            self.assertFalse({"CUDA_DEVICE_ORDER", "GGML_CUDA_DEVICES", "LLAMA_ARG_DEVICE"} & env.keys())

    def test_unavailable_selection_prevents_launch(self):
        with patch("build_llama.verify", return_value=self.root), patch("subprocess.run", side_effect=AssertionError):
            for options in ({"node": 0}, {"luid": LUID}, {"luid": LUID, "node": 1}):
                with self.subTest(options=options), self.assertRaises(ValueError):
                    check_llama.check(self.root, **options)

    def test_selected_report_requires_one_physical_device_and_one_cuda0_row(self):
        for stdout in (
            "", "Available devices:\n  (none)\n", self.stdout.replace("CUDA0", "CUDA1"),
            self.stdout + "  CUDA1: same (8192 MiB, 4096 MiB free)\n", self.stdout + "  CPU: other\n",
            self.stdout + self.stdout.splitlines()[1], self.stdout.replace("Available devices:", "Unknown:"),
            self.stdout.replace("4096", "?"),
        ):
            with self.subTest(stdout=stdout), self.assertRaises(ValueError) as error:
                check_llama.check_devices(self.root, SimpleNamespace(stdout=stdout, stderr=self.stderr), selected=True)
            self.assertNotIn(GPU, str(error.exception))
        for stderr in (
            *(self.stderr.replace("found 1", f"found {n}") for n in ("0", "2", "10", "01", "1.0", "1x")),
            self.stderr.replace("found 1", "failed to initialize CUDA:"),
            self.stderr + self.stderr.splitlines()[0], self.stderr + "I ggml_cuda_init: emulating 2 devices\n",
            self.stderr.replace("loaded CUDA", "missing CUDA"),
        ):
            with self.subTest(stderr=stderr), self.assertRaises(ValueError) as error:
                check_llama.check_devices(self.root, SimpleNamespace(stdout=self.stdout, stderr=stderr), selected=True)
            self.assertNotIn(GPU, str(error.exception))

    def test_failure_does_not_echo_server_output(self):
        for result in (
            SimpleNamespace(stderr=GPU), OSError(GPU), subprocess.TimeoutExpired(GPU, 60),
            subprocess.CalledProcessError(1, GPU, stderr=GPU), UnicodeError(GPU),
        ):
            with (
                self.subTest(result=result), patch("build_llama.verify", return_value=self.root),
                patch("subprocess.run", side_effect=[result]) as run, self.assertRaises(ValueError) as error,
            ):
                check_llama.check(self.root, luid=LUID, node=31)
            run.assert_called_once()
            self.assertNotIn(GPU, "".join(traceback.format_exception(error.exception)))
            self.assertNotIn("CUDA_VISIBLE_DEVICES", os.environ)


def pin(data):
    return len(data), hashlib.sha256(data).hexdigest()


class LlamaTest(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(TemporaryDirectory()))
        self.output = self.root / "llama"
        self.inputs = {build_llama.LICENSE_URL: b"LICENSE-llama.cpp"}
        self.fetch = self.enterContext(patch("build_llama.urlopen", side_effect=self.download))
        self.enterContext(patch.dict(build_llama.FILES, {name: pin(name.encode()) for name in build_llama.FILES}))

    def download(self, url, timeout):
        return io.BytesIO(self.inputs[url])

    def archives(self, *, missing=None, changed=None):
        archives = {}
        for url, (_, _, files, prefix) in build_llama.ARCHIVES.items():
            buf = io.BytesIO()
            with zipfile.ZipFile(buf, "w") as archive:
                for name in files:
                    if name != missing:
                        archive.writestr(prefix + name, name.upper() if name == changed else name)
                archive.writestr("llama-cli.exe", "unrelated")
                archive.writestr("ggml-rpc.dll", "unrelated")
                archive.writestr("debug_nonredist/vcruntime140d.dll", "debug")
            self.inputs[url] = buf.getvalue()
            archives[url] = (*pin(self.inputs[url]), files, prefix)
        self.enterContext(patch.dict(build_llama.ARCHIVES, archives))

    def test_move_only_server_files_and_refuse_overwrite(self):
        self.archives()
        build_llama.build(self.output)
        self.assertEqual(list(self.root.iterdir()), [self.output])
        with self.assertRaises(FileExistsError):
            build_llama.build(self.output)
        self.assertEqual(self.fetch.call_count, 4)
        moved = self.output.rename(self.root / "Moved 推理")
        self.assertEqual(build_llama.verify(moved), moved)
        self.assertEqual({path.name for path in moved.iterdir()}, build_llama.FILES.keys())
        self.assertEqual(set(build_llama.CRT), {"msvcp140.dll", "vcruntime140.dll", "vcruntime140_1.dll"})
        self.assertEqual(set(build_llama.CUDA), {"cudart64_13.dll", "cublas64_13.dll", "cublasLt64_13.dll"})
        for name in (
            "llama-server.exe", "ggml-cuda.dll", "ggml-cpu-x64.dll", "LICENSE-LLVM-OpenMP", "LICENSE-llama.cpp",
        ):
            self.assertEqual((moved / name).read_bytes(), name.encode())

    def test_bad_download_stops_before_unpacking(self):
        self.archives()
        first = self.inputs[next(iter(build_llama.ARCHIVES))]
        for data, error in ((first[:-1], "Size"), (first + b"!", "Oversized"), (b"!" + first[1:], "SHA-256")):
            self.fetch.side_effect = [io.BytesIO(data)]
            with (
                self.subTest(error=error),
                patch("zipfile.ZipFile", side_effect=AssertionError),
                self.assertRaisesRegex(ValueError, error),
            ):
                build_llama.build(self.output)
            self.assertEqual(list(self.root.iterdir()), [])

    def test_interruption_after_extracting_server_cleans_up(self):
        self.archives()
        first = self.inputs[next(iter(build_llama.ARCHIVES))]
        alias = self.output / ".." / self.output.name
        for output in (self.output, alias, self.output / "tmp" / ".."):
            with self.subTest(output=output):
                self.fetch.side_effect = [io.BytesIO(first), KeyboardInterrupt()]
                with self.assertRaises(KeyboardInterrupt):
                    build_llama.build(output)
                self.assertEqual(list(self.root.iterdir()), [])
        self.fetch.side_effect = self.download
        build_llama.build(alias)
        build_llama.verify(self.output)

    def test_missing_or_changed_member_never_publishes(self):
        self.archives(missing="cudart64_13.dll")
        with self.assertRaisesRegex(KeyError, "cudart64_13.dll"):
            build_llama.build(self.output)
        self.assertEqual(list(self.root.iterdir()), [])
        self.archives(changed="vcruntime140.dll")
        with self.assertRaisesRegex(ValueError, "SHA-256.*vcruntime140.dll"):
            build_llama.build(self.output)
        self.assertEqual(list(self.root.iterdir()), [])

    def test_bad_notice_after_extraction_rolls_back_the_stage(self):
        self.archives()
        self.inputs[build_llama.LICENSE_URL] = b"license-llama.cpp"
        with self.assertRaisesRegex(ValueError, "SHA-256.*LICENSE-llama.cpp"):
            build_llama.build(self.output)
        self.assertEqual(list(self.root.iterdir()), [])

    def test_missing_damaged_or_extra_files_stop_before_launch(self):
        self.archives()
        build_llama.build(self.output)
        moved = self.output.rename(self.root / "Moved")
        self.enterContext(patch("subprocess.run", side_effect=AssertionError))
        for path in list(moved.iterdir()):
            path.unlink()
            with self.subTest(missing=path.name), self.assertRaises(FileNotFoundError):
                check_llama.check(moved)
            path.write_bytes(b"x" * len(path.name))
            with self.subTest(changed=path.name), self.assertRaisesRegex(ValueError, "SHA-256"):
                check_llama.check(moved)
            path.write_bytes(path.name.encode())
        (moved / "ggml-cpu-extra.dll").touch()
        with self.assertRaisesRegex(ValueError, "Unexpected.*ggml-cpu-extra"):
            check_llama.check(moved)

    def test_server_uses_the_moved_directory_and_a_clean_environment(self):
        self.archives()
        build_llama.build(self.output)
        moved = self.output.rename(self.root / "Moved 推理")
        cpu = moved / "ggml-cpu-x64.dll"
        version = SimpleNamespace(stderr=VERSION + "\n")
        report = SimpleNamespace(stdout="Available devices:\n  (none)\n", stderr=(
            "E ggml_cuda_init: failed to initialize CUDA: no driver\n"
            f"I load_backend: loaded CUDA backend from {moved / 'ggml-cuda.dll'}\n"
            f"I load_backend: loaded CPU backend from {cpu}\n"
        ))
        with (
            patch.dict(os.environ, SystemRoot="Windows", GGML_BACKEND_PATH="other", LLAMA_ARG_MODEL="external",
                       CUDA_VISIBLE_DEVICES="0"),
            patch("check_llama.cuda_uuid", side_effect=AssertionError),
            patch("subprocess.run", side_effect=[version, report]) as run,
            patch("check_llama.check_libraries") as libraries,
            patch("builtins.print"),
        ):
            check_llama.main([str(moved / ".." / moved.name)])
        libraries.assert_called_once_with(moved, cpu)
        for call in run.call_args_list:
            self.assertEqual(call.args[0][0], moved / "llama-server.exe")
            self.assertEqual(call.kwargs["cwd"], moved)
            self.assertEqual(call.kwargs["env"]["PATH"], "")
            self.assertNotIn("GGML_BACKEND_PATH", call.kwargs["env"])
            self.assertNotIn("LLAMA_ARG_MODEL", call.kwargs["env"])
            self.assertNotIn("CUDA_VISIBLE_DEVICES", call.kwargs["env"])
        for log in (
            report.stderr.replace("loaded CUDA", "missing CUDA"),
            report.stderr.replace(str(cpu), str(self.root / cpu.name)),
            report.stderr.replace("ggml_cuda_init", "unknown"),
        ):
            with self.assertRaises(ValueError):
                check_llama.check_devices(moved, SimpleNamespace(stdout=report.stdout, stderr=log))

    def test_an_external_cuda_library_cannot_hide_a_missing_one(self):
        cpu = self.output / "ggml-cpu-x64.dll"
        dlls = {self.output / name for name in build_llama.FILES
                if name.endswith(".dll") and not name.startswith("ggml-cpu-")} | {cpu}
        missing = dlls - {self.output / "cudart64_13.dll"}
        external = self.root / "cudart64_13.dll"
        for paths in (missing, missing | {external}, dlls | {external}):
            with (
                patch("ctypes.WinDLL", create=True),
                patch("check_llama.loaded_modules", side_effect=[[], paths]),
                self.assertRaisesRegex(ValueError, "cudart64_13.dll"),
            ):
                check_llama.check_libraries(self.output, cpu)

    def test_links_and_windows_reparse_points(self):
        self.archives()
        build_llama.build(self.output)
        lstat = Path.lstat
        for target in (self.output, self.output / "ggml-cuda.dll"):
            for mode, flags in ((stat.S_IFLNK, 0), (target.stat().st_mode, stat.FILE_ATTRIBUTE_REPARSE_POINT)):
                def metadata(path):
                    if path == target:
                        return SimpleNamespace(st_mode=mode, st_file_attributes=flags)
                    return lstat(path)

                with patch.object(Path, "lstat", metadata), self.assertRaises(ValueError):
                    build_llama.verify(self.output)
