"""The API smoke checks the native cache without following links."""

import os
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

import smoke_transcription_api as smoke


class NativeFiles(unittest.TestCase):
    def test_cold_cache_leaves_account_stores_untouched(self):
        with TemporaryDirectory() as directory:
            home = Path(directory).resolve()
            location = home / ".local/state/boubou/location"
            location.parent.mkdir(parents=True)
            saved = home / "previous data "
            location.write_bytes(f"{saved}\n".encode())
            previous = home / "old-cache/boubou"
            location.with_name("previous-cache").write_bytes(f"{previous}\n".encode())
            with patch.dict(os.environ, HOME=str(home), XDG_DATA_HOME=str(home / "xdg")):
                for path in (home / "Library/Application Support/boubou/desktop", home / ".local/share/boubou",
                             home / "xdg/boubou", home / ".cache/boubou", saved, previous):
                    path.parent.mkdir(parents=True, exist_ok=True)
                    with self.assertRaises(smoke.SmokeError):
                        smoke.cold_cache(path)
                    self.assertFalse(path.exists())
                self.assertEqual(smoke.cold_cache(home / "scratch"), home / "scratch")

    def test_inventory_checks_file_identity_and_digest(self):
        with TemporaryDirectory() as directory:
            cache = Path(directory)
            folder = cache / "qwen/hub"
            folder.mkdir(parents=True)
            file = folder / "model"
            file.write_bytes(b"first")
            initial = smoke.inventory(cache)
            stamp = file.stat().st_mtime_ns
            file.write_bytes(b"other")
            os.utime(file, ns=(stamp, stamp))
            self.assertNotEqual(smoke.inventory(cache), initial)
            file.write_bytes(b"first")
            os.utime(file, ns=(stamp, stamp))
            self.assertEqual(smoke.inventory(cache), initial)
            other = cache / "copy"
            file.rename(other)
            file.symlink_to(other)
            with self.assertRaises(smoke.SmokeError):
                smoke.inventory(cache)
            file.unlink()
            other.rename(file)
            (cache / "qwen/runtimes").mkdir()
            with self.assertRaises(smoke.SmokeError):
                smoke.inventory(cache)


if __name__ == "__main__":
    unittest.main()
