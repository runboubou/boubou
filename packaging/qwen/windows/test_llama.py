"""Exercise Windows llama.cpp packaging with tiny archives and no network."""

import hashlib
import io
import os
import stat
import unittest
import zipfile
from pathlib import Path
from tempfile import TemporaryDirectory
from types import SimpleNamespace
from unittest.mock import patch

import build_llama
import check_llama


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
        version = SimpleNamespace(stderr="version: 0.8.0-dev (build 11960, commit 8642541b2)\n")
        report = SimpleNamespace(stdout="Available devices:\n  (none)\n", stderr=(
            "E ggml_cuda_init: failed to initialize CUDA: no driver\n"
            f"I load_backend: loaded CUDA backend from {moved / 'ggml-cuda.dll'}\n"
            f"I load_backend: loaded CPU backend from {cpu}\n"
        ))
        with (
            patch.dict(os.environ, SystemRoot="Windows", GGML_BACKEND_PATH="other", LLAMA_ARG_MODEL="external"),
            patch("subprocess.run", side_effect=[version, report]) as run,
            patch("check_llama.check_libraries") as libraries,
            patch("builtins.print"),
        ):
            check_llama.check(moved / ".." / moved.name)
        libraries.assert_called_once_with(moved, cpu)
        for call in run.call_args_list:
            self.assertEqual(call.args[0][0], moved / "llama-server.exe")
            self.assertEqual(call.kwargs["cwd"], moved)
            self.assertEqual(call.kwargs["env"]["PATH"], "")
            self.assertNotIn("GGML_BACKEND_PATH", call.kwargs["env"])
            self.assertNotIn("LLAMA_ARG_MODEL", call.kwargs["env"])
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
