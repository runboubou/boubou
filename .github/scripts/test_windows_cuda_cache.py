"""A caller with storage access alone cannot supply objects to a release build."""

from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import Mock
from zipfile import ZipFile

from windows_cuda_cache import KEY, transfer


class CudaCache(unittest.TestCase):
    def test_only_authenticated_compiler_entries_cross_builds(self):
        root = Path(self.enterContext(TemporaryDirectory()))
        cache = root / "cold"
        entry = "a/1/" + "b" * 38
        (cache / entry).parent.mkdir(parents=True)
        (cache / entry).write_bytes(b"compiled")
        (cache / "ccache.conf").write_text("untrusted")
        (cache / "worker.exe").touch()
        bucket = Mock()
        key = b"build-only"
        stored = root / "stored.zip"
        metadata = {}

        def put(*args):
            stored.write_bytes(Path(args[args.index("--body") + 1]).read_bytes())
            metadata["mac"] = args[args.index("--metadata") + 1].removeprefix("mac=")

        def get(name, path):
            self.assertEqual(name, KEY)
            path.write_bytes(stored.read_bytes())
            return {"ETag": "seen", "Metadata": metadata}

        bucket.request.side_effect = put
        bucket.get.side_effect = get
        counters = root / "counters"
        (counters / "b").mkdir(parents=True)
        (counters / "b/stats").touch()
        transfer("save", bucket, counters, key)
        bucket.request.assert_not_called()
        transfer("save", bucket, cache, key)
        self.assertEqual(bucket.request.call_args.args[-2:], ("--if-none-match", "*"))
        with ZipFile(stored) as archive:
            self.assertEqual(archive.namelist(), [entry])
        warm = root / "warm"
        transfer("restore", bucket, warm, key)
        self.assertEqual((warm / entry).read_bytes(), b"compiled")
        (warm / "a/stats").touch()
        transfer("save", bucket, warm, key)
        bucket.request.assert_called_once()
        (warm / "a/1" / ("c" * 38)).touch()
        transfer("save", bucket, warm, key)
        self.assertEqual(bucket.request.call_args.args[-2:], ("--if-match", "seen"))

        for invalid in (b"other", key):
            if invalid == key:
                with ZipFile(stored, "a") as archive:
                    archive.writestr("c/2/1234", "modified")
            with self.assertRaisesRegex(ValueError, "Untrusted"):
                transfer("restore", bucket, root / "new", invalid)
            self.assertFalse((root / "new").exists())
