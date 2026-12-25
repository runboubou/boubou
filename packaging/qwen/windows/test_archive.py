"""Check Windows T1 packaging without network access, weights or a GPU."""

import gzip
import hashlib
import io
import json
import os
import runpy
import stat
import sys
import tarfile
import unittest
import zlib
from pathlib import Path
from tempfile import TemporaryDirectory
from types import SimpleNamespace
from unittest.mock import patch

import build_archive
import build_speech_archive
import build_speech_transcription_archive
import build_transcription_archive

FILES = {
    "py/python.exe": b"python",
    "py/Lib/site-packages/" + "package/" * 12 + "script (dev).tmpl": b"",
    "py/licenses/components.json": b"{}",
    "model/qwen.gguf": b"GGUF",
    "stt/model.safetensors": b"s" * 512,
    "llm/llama-server.exe": b"server",
    "tts/alba.safetensors": b"v" * 513,
    "vad/smart-turn.onnx": b"detector",
}


def sha256(data):
    return hashlib.sha256(data).hexdigest()


class ArchiveTest(unittest.TestCase):
    def setUp(self):
        self.work = Path(self.enterContext(TemporaryDirectory()))
        self.root = self.work / "临时"
        self.output = self.work / "pair"
        for name, data in FILES.items():
            path = self.root / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)

    def pack(self):
        build_archive.write_archive(self.root, self.output)
        index = json.loads((self.output / "index.json").read_bytes())
        return (self.output / "runner.tar.gz").read_bytes(), index

    def test_full_extraction_and_reproducibility(self):
        data, index = self.pack()
        self.assertEqual((index["version"], index["profile"]), (1, "T1"))
        self.assertEqual((index["size"], index["sha256"]), (len(data), sha256(data)))
        self.assertEqual(index["installed_size"], sum(map(len, FILES.values())))
        moved = self.work / "Moved 语音"
        with tarfile.open(self.output / "runner.tar.gz") as archive:
            self.assertEqual(archive.getnames(), sorted(FILES))
            archive.extractall(moved, filter="data")
        with (
            gzip.open(self.output / "runner.tar.gz", "rb") as stream,
            tarfile.open(fileobj=stream, mode="r|") as archive,
        ):
            self.assertEqual({item.name: archive.extractfile(item).read() for item in archive}, FILES)
        for name, expected in FILES.items():
            path = moved / name
            self.assertEqual(path.read_bytes(), expected)
            path.chmod(0o755)
            os.utime(path, (1234567890, 1234567890))
        second = self.work / "second"
        build_archive.write_archive(moved, second)
        for name in ("runner.tar.gz", "index.json"):
            self.assertEqual((second / name).read_bytes(), (self.output / name).read_bytes())

    def test_each_range_is_one_complete_member_including_the_last(self):
        data, index = self.pack()
        self.assertEqual([entry["path"] for entry in index["entries"]], sorted(FILES))
        offset = 0
        for entry in index["entries"]:
            self.assertEqual(entry["offset"], offset)
            end = offset + entry["compressed_size"]
            part = data[offset:end]
            self.assertEqual(sha256(part), entry["compressed_sha256"])
            self.assertEqual(part[3:8], bytes(5))  # No gzip filename or timestamp.
            decoder = zlib.decompressobj(wbits=31)
            plain = decoder.decompress(part)
            self.assertTrue(decoder.eof)
            self.assertEqual(decoder.unused_data, b"")
            with tarfile.open(fileobj=io.BytesIO(plain), mode="r:") as archive:
                info, = archive.getmembers()
                self.assertTrue(info.isreg())
                self.assertEqual(info.name, entry["path"])
                self.assertEqual((info.uid, info.gid, info.uname, info.gname, info.mtime), (0, 0, "", "", 0))
                content = archive.extractfile(info).read()
                self.assertEqual(content, FILES[info.name])
                self.assertEqual((entry["size"], entry["sha256"]), (len(content), sha256(content)))
                padding = -len(content) % 512 + (1024 if end == len(data) else 0)
                self.assertEqual(plain[info.offset_data + info.size:], bytes(padding))
            offset = end
        self.assertEqual(offset, len(data))

    def test_damage_to_header_and_trailer(self):
        data, index = self.pack()
        last = index["entries"][-1]
        damaged = bytearray(data[last["offset"]:])
        damaged[4] ^= 1  # Changing gzip mtime leaves all installed bytes and the CRC intact.
        self.assertEqual(gzip.decompress(damaged), gzip.decompress(data[last["offset"]:]))
        self.assertNotEqual(sha256(damaged), last["compressed_sha256"])
        self.assertNotEqual(sha256(data[:last["offset"]] + damaged), index["sha256"])
        damaged[-1] ^= 1
        with self.assertRaises(gzip.BadGzipFile):
            gzip.decompress(damaged)

    def test_wide_offsets_and_bounded_reads(self):
        prior = 2**32 + 17
        data = b"x" * (1024**2 + 5)
        source, stream = io.BytesIO(data), io.BytesIO()
        tell = stream.tell
        with (
            patch.object(stream, "tell", side_effect=lambda: prior + tell()),
            patch.object(source, "read", wraps=source.read) as read,
        ):
            entry = build_archive.write_member(
                stream, hashlib.sha256(), source, "model/qwen.gguf", len(data), True
            )
        self.assertEqual((entry["offset"], entry["compressed_size"]), (prior, tell()))
        self.assertEqual(entry["sha256"], sha256(data))
        self.assertEqual([call.args for call in read.call_args_list], [(1024**2,), (5,), (1,)])

    def test_changed_size_stops_packing(self):
        for size in (3, 2_740_937_888):
            stream = io.BytesIO()
            source = io.BytesIO(FILES["model/qwen.gguf"])
            with self.subTest(size=size), self.assertRaisesRegex(ValueError, "Size changed"):
                build_archive.write_member(stream, hashlib.sha256(), source, "model/qwen.gguf", size, False)
            header = gzip.decompress(stream.getvalue())[:512]
            self.assertEqual(tarfile.TarInfo.frombuf(header, "ascii", "strict").size, size)

    def test_same_size_replacement_at_open_is_rejected(self):
        target = self.root / "model/qwen.gguf"
        other = self.work / "other"
        other.write_bytes(b"TEST")
        timestamp = target.stat().st_mtime_ns
        os.utime(other, ns=(timestamp, timestamp))
        original_open = Path.open

        def substitute(path, *args, **kwargs):
            if path == target:
                other.replace(target)
            return original_open(path, *args, **kwargs)

        with patch.object(Path, "open", substitute), self.assertRaisesRegex(ValueError, "changed"):
            self.pack()

    @unittest.skipUnless(os.name == "posix", "No Windows symlink privileges required")
    def test_link_to_the_original_file_is_rejected_after_scan(self):
        target = self.root / "model/qwen.gguf"
        files = build_archive.staged_files(self.root)
        original = target.rename(self.work / "other")
        target.symlink_to(original)
        with (
            patch("build_archive.staged_files", return_value=files),
            self.assertRaisesRegex(ValueError, "changed"),
        ):
            self.pack()

    def test_extra_missing_or_empty_component(self):
        graph = self.root / "mul_1.onnx"
        graph.touch()
        with self.assertRaisesRegex(ValueError, "Unexpected component"):
            self.pack()
        graph.unlink()
        (self.root / "model/qwen.gguf").unlink()
        with self.assertRaisesRegex(ValueError, "empty"):
            self.pack()
        (self.root / "model").rmdir()
        with self.assertRaisesRegex(ValueError, "Missing"):
            self.pack()
        self.assertFalse(self.output.exists())

    def test_windows_names_and_case_aliases(self):
        # Simulate names a Windows checkout cannot create, including a directory alias.
        iterdir = Path.iterdir

        def extra(path):
            yield from iterdir(path)
            if path == self.root / "py":
                yield path / name

        names = (
            "lib", "PYTHON.EXE", "foo.", "foo ", "foo:bar", "PROGRA~1", "a?b",
            "aux.dat", "CON .txt", "prn", "NuL", "COM1  .md", "lpt9.py", "COM¹", "CONOUT$",
        )
        for name in names:
            with (
                self.subTest(name=name),
                patch.object(Path, "iterdir", extra),
                self.assertRaisesRegex(ValueError, "Unsafe"),
            ):
                self.pack()

        for name in ("context.py", "auxiliary.dll", "COM10", ".libs"):
            (self.root / "py" / name).touch()
        self.pack()

    def test_links_reparse_points_and_special_files(self):
        lstat = Path.lstat
        for path, mode, flags, links in (
            (self.root, stat.S_IFDIR, stat.FILE_ATTRIBUTE_REPARSE_POINT, 1),
            (self.root / "py/Lib", stat.S_IFDIR, stat.FILE_ATTRIBUTE_REPARSE_POINT, 1),
            (self.root / "py/python.exe", stat.S_IFREG, stat.FILE_ATTRIBUTE_REPARSE_POINT, 1),
            (self.root / "stt", stat.S_IFLNK, 0, 1),
            (self.root / "model/qwen.gguf", stat.S_IFREG, 0, 2),
            (self.root / "model/qwen.gguf", stat.S_IFIFO, 0, 1),
        ):
            def metadata(item):
                if item == path:
                    return SimpleNamespace(st_mode=mode, st_file_attributes=flags, st_nlink=links)
                return lstat(item)

            with (
                self.subTest(path=path, mode=mode),
                patch.object(Path, "lstat", metadata),
                self.assertRaises(ValueError),
            ):
                self.pack()
            self.assertFalse(self.output.exists())


class TranscriptionArchiveTest(unittest.TestCase):
    def setUp(self):
        self.work = Path(self.enterContext(TemporaryDirectory()))
        self.root = self.work / "runner"
        self.output = self.work / "pair"
        self.files = {
            "py/pythonw.exe": b"python",
            "py/Lib/site-packages/helper.py": b"helper",
            "stt/manifest.json": b"manifest",
            "stt/model.safetensors": b"model",
            "stt/tokenizer.model": b"tokenizer",
        }
        for name, data in self.files.items():
            path = self.root / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)

    def test_selected_archive_contains_exact_files_and_readable_index(self):
        build_archive.write_archive(self.root, self.output, profile="transcription")
        data = (self.output / "runner.tar.gz").read_bytes()
        index = json.loads((self.output / "index.json").read_bytes())
        self.assertEqual((index["version"], index["profile"]), (1, "transcription"))
        self.assertEqual((index["size"], index["sha256"]), (len(data), sha256(data)))
        self.assertEqual(index["installed_size"], sum(map(len, self.files.values())))
        self.assertEqual([entry["path"] for entry in index["entries"]], sorted(self.files))
        with tarfile.open(self.output / "runner.tar.gz") as archive:
            self.assertEqual({item.name: archive.extractfile(item).read() for item in archive}, self.files)

    def test_rejects_missing_extra_and_unknown_profile(self):
        for name in ("py/pythonw.exe", "stt/manifest.json", "stt/model.safetensors", "stt/tokenizer.model"):
            path = self.root / name
            content = path.read_bytes()
            path.unlink()
            with self.subTest(missing=name), self.assertRaises(ValueError):
                build_archive.write_archive(self.root, self.output, profile="transcription")
            self.assertFalse(self.output.exists())
            path.write_bytes(content)
        for name in ("stt/extra", "stt/nested/extra", "tts/model"):
            path = self.root / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(b"extra")
            with self.subTest(extra=name), self.assertRaises(ValueError):
                build_archive.write_archive(self.root, self.output, profile="transcription")
            self.assertFalse(self.output.exists())
            path.unlink()
            if name in ("stt/nested/extra", "tts/model"):
                path.parent.rmdir()
        with self.assertRaises(ValueError):
            build_archive.write_archive(self.root, self.output, profile="other")
        self.assertFalse(self.output.exists())

    def test_builder_uses_local_nemo_and_publishes_only_selected_pair(self):
        def stage(path):
            for name, data in self.files.items():
                if name.startswith(path.name + "/"):
                    target = path.parent / name
                    target.parent.mkdir(parents=True, exist_ok=True)
                    target.write_bytes(data)

        source = self.work / "source.nemo"
        with (patch("build_runtime.build", side_effect=stage) as runtime,
              patch("build_parakeet.build", side_effect=lambda nemo, dest: stage(dest)) as parakeet,
              patch("socket.socket.connect", side_effect=AssertionError)):
            build_transcription_archive.build(source, self.output)
        runtime.assert_called_once()
        self.assertEqual(parakeet.call_args.args[0], source)
        self.assertEqual(parakeet.call_args.args[1].name, "stt")
        self.assertEqual({item.name for item in self.output.iterdir()}, {"runner.tar.gz", "index.json"})
        self.assertEqual(json.loads((self.output / "index.json").read_bytes())["profile"], "transcription")
        with tarfile.open(self.output / "runner.tar.gz") as archive:
            self.assertEqual(archive.getnames(), sorted(self.files))
        with self.assertRaises(FileExistsError):
            build_transcription_archive.build(source, self.output)


class SpeechTranscriptionArchiveTest(unittest.TestCase):
    def setUp(self):
        self.work = Path(self.enterContext(TemporaryDirectory()))
        self.root = self.work / "runner"
        self.output = self.work / "pair"
        self.files = {
            "py/pythonw.exe": b"python",
            "py/Lib/site-packages/helper.py": b"helper",
            "stt/manifest.json": b"manifest",
            "stt/model.safetensors": b"stt-model",
            "stt/tokenizer.model": b"stt-tokenizer",
            "tts/alba.safetensors": b"alba",
            "tts/eve.safetensors": b"eve",
            "tts/model.safetensors": b"tts-model",
            "tts/tokenizer.json": b"tts-tokenizer",
        }
        for name, data in self.files.items():
            path = self.root / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)

    def test_combined_archive_round_trip(self):
        build_archive.write_archive(self.root, self.output, profile="speech-transcription")
        data = (self.output / "runner.tar.gz").read_bytes()
        index = json.loads((self.output / "index.json").read_bytes())
        self.assertEqual((index["version"], index["profile"]), (1, "speech-transcription"))
        self.assertEqual((index["size"], index["sha256"]), (len(data), sha256(data)))
        self.assertEqual(index["installed_size"], sum(map(len, self.files.values())))
        self.assertEqual([entry["path"] for entry in index["entries"]], sorted(self.files))
        with tarfile.open(self.output / "runner.tar.gz") as archive:
            self.assertEqual({item.name: archive.extractfile(item).read() for item in archive}, self.files)

    def test_combined_refuses_missing_extra_and_wrong_profile(self):
        for name in self.files:
            if name == "py/Lib/site-packages/helper.py":
                continue
            path = self.root / name
            content = path.read_bytes()
            path.unlink()
            with self.subTest(missing=name), self.assertRaises(ValueError):
                build_archive.write_archive(self.root, self.output, profile="speech-transcription")
            self.assertFalse(self.output.exists())
            path.write_bytes(content)
        for name in ("stt/extra", "tts/extra", "llm/server"):
            path = self.root / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(b"extra")
            with self.subTest(extra=name), self.assertRaises(ValueError):
                build_archive.write_archive(self.root, self.output, profile="speech-transcription")
            self.assertFalse(self.output.exists())
            path.unlink()
            if name == "llm/server":
                path.parent.rmdir()
        for profile in ("speech", "transcription", "other"):
            with self.subTest(profile=profile), self.assertRaises(ValueError):
                build_archive.write_archive(self.root, self.output, profile=profile)
            self.assertFalse(self.output.exists())

    def test_builder_uses_local_nemo_and_only_selected_components(self):
        def stage(path):
            for name, data in self.files.items():
                if name.startswith(path.name + "/"):
                    target = path.parent / name
                    target.parent.mkdir(parents=True, exist_ok=True)
                    target.write_bytes(data)

        source = self.work / "source.nemo"
        with (patch("build_runtime.build", side_effect=stage) as runtime,
              patch("build_pocket.build", side_effect=stage) as pocket,
              patch("build_parakeet.build", side_effect=lambda nemo, dest: stage(dest)) as parakeet,
              patch("socket.socket.connect", side_effect=AssertionError)):
            build_speech_transcription_archive.build(source, self.output)
        runtime.assert_called_once()
        pocket.assert_called_once()
        self.assertEqual(parakeet.call_args.args[0], source)
        self.assertEqual(parakeet.call_args.args[1].name, "stt")
        self.assertEqual({item.name for item in self.output.iterdir()}, {"runner.tar.gz", "index.json"})
        self.assertEqual(json.loads((self.output / "index.json").read_bytes())["profile"], "speech-transcription")
        with tarfile.open(self.output / "runner.tar.gz") as archive:
            self.assertEqual(archive.getnames(), sorted(self.files))
        with self.assertRaises(FileExistsError):
            build_speech_transcription_archive.build(source, self.output)


class SpeechArchiveTest(unittest.TestCase):
    def setUp(self):
        self.work = Path(self.enterContext(TemporaryDirectory()))
        self.root = self.work / "runner"
        self.output = self.work / "pair"
        self.files = {
            "py/pythonw.exe": b"python",
            "py/Lib/site-packages/helper.py": b"helper",
            "tts/alba.safetensors": b"alba",
            "tts/eve.safetensors": b"eve",
            "tts/model.safetensors": b"model",
            "tts/tokenizer.json": b"tokenizer",
        }
        for name, data in self.files.items():
            path = self.root / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)

    def test_speech_archive_has_only_selected_files_and_consistent_index(self):
        build_archive.write_archive(self.root, self.output, profile="speech")
        data = (self.output / "runner.tar.gz").read_bytes()
        index = json.loads((self.output / "index.json").read_bytes())
        self.assertEqual((index["version"], index["profile"]), (1, "speech"))
        self.assertEqual((index["size"], index["sha256"]), (len(data), sha256(data)))
        self.assertEqual(index["installed_size"], sum(map(len, self.files.values())))
        self.assertEqual([entry["path"] for entry in index["entries"]], sorted(self.files))
        with tarfile.open(self.output / "runner.tar.gz") as archive:
            self.assertEqual({item.name: archive.extractfile(item).read() for item in archive}, self.files)

    def test_rejects_forbidden_missing_and_extra_files_before_output(self):
        for name in ("tts/tokenizer.json", "py/pythonw.exe"):
            path = self.root / name
            content = path.read_bytes()
            path.unlink()
            with self.subTest(missing=name), self.assertRaises(ValueError):
                build_archive.write_archive(self.root, self.output, profile="speech")
            self.assertFalse(self.output.exists())
            path.write_bytes(content)
        for name in ("tts/extra", "tts/nested/extra", "stt/model"):
            path = self.root / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(b"unexpected")
            with self.subTest(extra=name), self.assertRaises(ValueError):
                build_archive.write_archive(self.root, self.output, profile="speech")
            self.assertFalse(self.output.exists())
            path.unlink()
            if name in ("tts/nested/extra", "stt/model"):
                path.parent.rmdir()
        with self.assertRaises(ValueError):
            build_archive.write_archive(self.root, self.output, profile="other")
        self.assertFalse(self.output.exists())

    def test_builder_stages_only_python_and_pocket_and_publishes_atomically(self):
        def stage(path):
            for name, data in self.files.items():
                if name.startswith(path.name + "/"):
                    target = path.parent / name
                    target.parent.mkdir(parents=True, exist_ok=True)
                    target.write_bytes(data)

        with (patch("build_runtime.build", side_effect=stage) as runtime,
              patch("build_pocket.build", side_effect=stage) as pocket,
              patch("socket.socket.connect", side_effect=AssertionError)):
            build_speech_archive.build(self.output)
            runtime.assert_called_once()
            pocket.assert_called_once()
        self.assertEqual({item.name for item in self.output.iterdir()}, {"runner.tar.gz", "index.json"})
        self.assertEqual(json.loads((self.output / "index.json").read_bytes())["profile"], "speech")
        with tarfile.open(self.output / "runner.tar.gz") as archive:
            self.assertEqual(archive.getnames(), sorted(self.files))
        with self.assertRaises(FileExistsError):
            build_speech_archive.build(self.output)


class ArchiveBuildTest(unittest.TestCase):
    def setUp(self):
        self.work = Path(self.enterContext(TemporaryDirectory()))
        self.gguf = self.work / "source.gguf"
        self.nemo = self.work / "source.nemo"
        self.output = self.work / "New 归档"
        self.enterContext(patch("socket.socket.connect", side_effect=AssertionError))
        for builder, name, inputs in (
            ("build_qwen", "model", (self.gguf,)),
            ("build_parakeet", "stt", (self.nemo,)),
            ("build_runtime", "py", ()),
            ("build_llama", "llm", ()),
            ("build_pocket", "tts", ()),
            ("build_vad", "vad", ()),
        ):
            def stage(*args, component=name, sources=inputs):
                self.assertEqual(args[:-1], sources)
                directory = args[-1]
                self.assertEqual(directory.name, component)
                self.assertFalse(self.output.exists())
                directory.mkdir()
                (directory / "data").write_bytes(component.encode())
                # Scratch files outside the six components must stay out of the archive.
                (directory.parent.parent / "mul_1.onnx").touch()

            self.enterContext(patch(f"{builder}.build", side_effect=stage))

    def test_cli_publishes_only_the_pair_in_a_new_directory(self):
        script = build_archive.__file__
        with patch.object(sys, "argv", [script, str(self.gguf), str(self.nemo), str(self.output)]):
            runpy.run_path(script, run_name="__main__")
        self.assertEqual(list(self.work.iterdir()), [self.output])
        self.assertEqual({p.name for p in self.output.iterdir()}, {"runner.tar.gz", "index.json"})
        with tarfile.open(self.output / "runner.tar.gz") as archive:
            components = ("llm", "model", "py", "stt", "tts", "vad")
            self.assertEqual(archive.getnames(), [f"{name}/data" for name in components])
        with self.assertRaises(FileExistsError):
            build_archive.build(self.gguf, self.nemo, self.output)
        build_archive.build_qwen.build.assert_called_once()

    def test_interruption_and_failed_publication_allow_a_clean_retry(self):
        output = self.output / ".." / self.output.name
        for target, error in (
            ("build_vad.build", OSError),
            ("build_archive.MemberWriter.write", KeyboardInterrupt),
            ("json.dump", KeyboardInterrupt),
            ("build_qwen.publish", OSError),
        ):
            with self.subTest(target=target), patch(target, side_effect=error), self.assertRaises(error):
                build_archive.build(self.gguf, self.nemo, output)
            self.assertEqual(list(self.work.iterdir()), [])
        build_archive.build(self.gguf, self.nemo, output)
        self.assertTrue((self.output / "index.json").is_file())

    def test_interrupted_stage_cleanup_allows_a_clean_retry(self):
        unlink = os.unlink

        def interrupt_once(path, *args, **kwargs):
            nonlocal interrupted
            if not interrupted and Path(path).name == "data":
                interrupted = True
                raise error
            return unlink(path, *args, **kwargs)

        for error in (KeyboardInterrupt, OSError):
            interrupted = False
            with self.subTest(error=error), patch("os.unlink", interrupt_once), self.assertRaises(error):
                build_archive.build(self.gguf, self.nemo, self.output)
            self.assertEqual(list(self.work.iterdir()), [])
        build_archive.build(self.gguf, self.nemo, self.output)
        self.assertTrue((self.output / "index.json").is_file())

    @unittest.skipUnless(sys.platform in ("linux", "win32"), "Windows and Linux builders")
    def test_another_writer_wins_after_the_final_check(self):
        publish = build_archive.build_qwen.publish

        def race(pair, output):
            output.mkdir()
            publish(pair, output)

        with patch("build_qwen.publish", side_effect=race), self.assertRaises(OSError):
            build_archive.build(self.gguf, self.nemo, self.output)
        self.assertEqual(list(self.work.iterdir()), [self.output])
        self.assertEqual(list(self.output.iterdir()), [])
