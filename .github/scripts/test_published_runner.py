import copy
import hashlib
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
from pathlib import Path
import tempfile
import threading
import unittest
from unittest.mock import patch

import published_runner as p

BUILT = bytes(range(256)) * 16
SHA = hashlib.sha256(BUILT).hexdigest()
NAME = "boubou-qwen-runner-0.1.0-beta.2-darwin-arm64.tar.gz"
URL = f"https://github.com/a/b/releases/download/v0.1.0-beta.2/{NAME}"
RELEASE = {"tag_name": "v0.1.0-beta.2", "draft": False, "assets": [
    {"name": NAME, "state": "uploaded", "size": len(BUILT), "digest": f"sha256:{SHA}", "browser_download_url": URL}]}


def changed(asset=None, **release):
    result = copy.deepcopy(RELEASE)
    result.update(release)
    result["assets"][0].update(asset or {})
    return result


class Find(unittest.TestCase):
    def test_finds_the_identical_asset_among_other_releases(self):
        other = changed({"digest": "sha256:" + "0" * 64})
        empty = {"tag_name": "v3", "draft": False, "assets": []}
        self.assertEqual(p.find([empty, other, RELEASE], "a/b", SHA, len(BUILT)), URL)

    def test_finds_nothing_without_an_identical_public_runner(self):
        for release in (changed(draft=True), changed({"digest": None}), changed({"digest": "sha256:" + "0" * 64}),
                        changed({"name": "boubou-qwen-runner-1-linux-x64.tar.gz"})):
            with self.subTest(release=release):
                self.assertIsNone(p.find([release], "a/b", SHA, len(BUILT)))

    def test_refuses_inconsistent_assets(self):
        for asset in ({"state": "starter"}, {"size": 1}, {"browser_download_url": URL + "x"}):
            with self.subTest(asset=asset), self.assertRaises(p.RunnerError):
                p.find([changed(asset)], "a/b", SHA, len(BUILT))


class Publish(unittest.TestCase):
    def setUp(self):
        test = self
        self.ranges, self.total, self.served = True, len(BUILT), BUILT

        class Handler(BaseHTTPRequestHandler):
            def do_GET(self):
                body, wanted = test.served, self.headers.get("Range")
                if wanted and test.ranges:
                    start, end = map(int, wanted.removeprefix("bytes=").split("-"))
                    self.send_response(206)
                    self.send_header("Content-Range", f"bytes {start}-{end}/{test.total}")
                    body = body[start:end + 1]
                else:
                    self.send_response(200)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *_):
                pass

        server = HTTPServer(("127.0.0.1", 0), Handler)
        thread = threading.Thread(target=server.serve_forever)
        thread.start()
        self.addCleanup(server.server_close)
        self.addCleanup(thread.join)
        self.addCleanup(server.shutdown)
        self.url = f"http://127.0.0.1:{server.server_port}/runner"
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.output = Path(temporary.name)
        (self.output / "runner.tar.gz").write_bytes(BUILT)
        self.runtime = {"url": "https://example.com/new", "size": len(BUILT), "sha256": SHA,
                        "sources_sha256": "current", "entries": [1]}
        self.manifest = self.output / "runtime.json"
        self.manifest.write_text(json.dumps(self.runtime, indent=2) + "\n")

    def publish(self):
        with patch.object(p, "find", return_value=self.url):
            return p.publish(self.output, "a/b", [])

    def refuses(self, reason):
        before = self.manifest.read_bytes()
        with self.assertRaisesRegex(ValueError, reason):
            self.publish()
        self.assertEqual(self.manifest.read_bytes(), before)

    def test_changes_only_the_url(self):
        self.assertEqual(self.publish(), self.url)
        self.assertEqual(json.loads(self.manifest.read_text()), {**self.runtime, "url": self.url})
        self.assertEqual({path.name for path in self.output.iterdir()}, {"runner.tar.gz", "runtime.json"})

    def test_a_new_runner_keeps_its_own_address(self):
        self.assertIsNone(p.publish(self.output, "a/b", []))
        self.assertEqual(json.loads(self.manifest.read_text()), self.runtime)

    def test_refuses_an_address_without_ranges(self):
        self.ranges = False
        self.refuses("does not support range requests")

    def test_refuses_a_range_of_another_file(self):
        self.total += 1
        self.refuses("does not support range requests")

    def test_refuses_other_bytes_in_or_before_the_range(self):
        for served, reason in ((BUILT[:-1] + b"x", "wrong range"), (b"x" + BUILT[1:], "Checksum mismatch")):
            self.served = served
            self.refuses(reason)

    def test_refuses_a_build_that_differs_from_its_manifest(self):
        (self.output / "runner.tar.gz").write_bytes(BUILT + b"x")
        self.refuses("does not match its manifest")


if __name__ == "__main__":
    unittest.main()
