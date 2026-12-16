"""Check Windows T1 packaging without network access, weights or a GPU."""

import gzip
import hashlib
import io
import json
import os
import stat
import tarfile
import unittest
import zlib
from pathlib import Path
from tempfile import TemporaryDirectory
from types import SimpleNamespace
from unittest.mock import patch

import build_archive

FILES = {
    "py/python.exe": b"python",
    "py/Lib/site-packages/" + "package/" * 12 + "script (dev).tmpl": b"",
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
            patch.object(Path, "open", return_value=source),
            patch.object(source, "read", wraps=source.read) as read,
        ):
            entry = build_archive.write_member(
                stream, hashlib.sha256(), self.root, "model/qwen.gguf", len(data), True
            )
        self.assertEqual((entry["offset"], entry["compressed_size"]), (prior, tell()))
        self.assertEqual(entry["sha256"], sha256(data))
        self.assertEqual([call.args for call in read.call_args_list], [(1024**2,), (5,), (1,)])

    def test_changed_size_stops_packing(self):
        for size in (3, 2_740_937_888):
            stream = io.BytesIO()
            with self.subTest(size=size), self.assertRaisesRegex(ValueError, "Size changed"):
                build_archive.write_member(stream, hashlib.sha256(), self.root, "model/qwen.gguf", size, False)
            header = gzip.decompress(stream.getvalue())[:512]
            self.assertEqual(tarfile.TarInfo.frombuf(header, "ascii", "strict").size, size)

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

        names = ("lib", "PYTHON.EXE", "aux.dat", "LPT1 .txt", "foo.", "foo ", "foo:bar", "PROGRA~1", "a?b")
        for name in names:
            with (
                self.subTest(name=name),
                patch.object(Path, "iterdir", extra),
                self.assertRaisesRegex(ValueError, "Unsafe"),
            ):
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
