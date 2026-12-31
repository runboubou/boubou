"""Reuse CUDA compiler results from protected builds, never their workers or Cargo targets."""

import argparse
import hmac
import json
import os
from pathlib import Path
import re
from tempfile import TemporaryDirectory
from zipfile import ZipFile

from release_store import Bucket, digest

KEY = "cache/windows-cuda.zip"
# ccache's hash directories contain results, manifests and eviction counters.
# Leave configuration, temporary files and logs out of the shared cache.
ENTRY = re.compile(r"(?:[0-9a-f]/)+(?:[0-9a-f]+|stats)")


def transfer(action, bucket, cache, key):
    if not key:
        raise ValueError("Missing CUDA cache authentication key")
    cache = cache.resolve()
    previous = cache.with_suffix(".json")
    with TemporaryDirectory(dir=cache.parent) as temp:
        path = Path(temp) / "cache.zip"

        def mac():
            return hmac.digest(key, digest(path).encode(), "sha256").hex()

        if action == "restore":
            response = bucket.get(KEY, path)
            if response is None:
                print("No previous CUDA build")
                return
            # Even a rejected cache can be replaced, but only if no other build updated it.
            previous.write_text(json.dumps([response["ETag"], []]))
            if not hmac.compare_digest(response["Metadata"]["mac"], mac()):
                raise ValueError("Untrusted CUDA cache")
            # Make a failed extraction indistinguishable from an empty cache to the compiler.
            staged = Path(temp) / "entries"
            with ZipFile(path) as archive:
                names = archive.namelist()
                for name in names:
                    if not ENTRY.fullmatch(name):
                        raise ValueError("Unexpected CUDA cache file")
                    archive.extract(name, staged)
            staged.rename(cache)
            previous.write_text(json.dumps([response["ETag"], names]))
            return

        etag, seen = json.loads(previous.read_bytes()) if previous.exists() else (None, [])
        files = {}
        for file in cache.rglob("*"):
            name = file.relative_to(cache).as_posix()
            if ENTRY.fullmatch(name) and file.is_file() and file.resolve() == file:
                files[name] = file
        # Cache hits change counters. Only new content keys warrant another upload.
        if all(name.endswith("/stats") for name in files.keys() - seen):
            print("No new CUDA objects")
            return
        with ZipFile(path, "w") as archive:
            for name, file in files.items():
                archive.write(file, name)
        condition = ("--if-match", etag) if etag else ("--if-none-match", "*")
        bucket.request("put-object", "--key", KEY, "--body", path, "--metadata", f"mac={mac()}", *condition)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=["restore", "save"])
    transfer(parser.parse_args().action, Bucket(os.environ["STAGE_BUCKET"]),
             Path(os.environ["CCACHE_DIR"]), os.environ.pop("CUDA_CACHE_KEY").encode())
