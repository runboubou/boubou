from contextlib import redirect_stderr, redirect_stdout
import gzip
import hashlib
import io
import json
from pathlib import Path
import platform
import subprocess
import sys
import tarfile
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "engines"))
import build_runner
from build_runner import indexed_archive, tree_digest


class IndexedRunnerTests(unittest.TestCase):
    def test_full_archive_and_individual_ranges_match_the_tree(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            source = root / "source"
            (source / "bin").mkdir(parents=True)
            (source / "bin/python").write_bytes(b"interpreter" * 1000)
            (source / "bin/python").chmod(0o755)
            (source / "bin/python3").symlink_to("python")
            (source / "empty").mkdir()
            # Exercise PAX long paths as well as an empty file.
            (source / ("script" * 25 + ".py")).write_text("print('hello')\n")
            (source / "empty-file").touch()
            archive = root / "runner.tar.gz"
            entries = indexed_archive(source, archive)
            data = archive.read_bytes()
            installed = root / "installed"
            with tarfile.open(archive, "r:gz") as tar:
                tar.extractall(installed, filter="data")
            self.assertEqual(tree_digest(source), tree_digest(installed))
            for entry in entries:
                if entry["kind"] != "file":
                    continue
                offset, size = entry["offset"], entry["compressed_size"]
                member = gzip.decompress(data[offset:offset + size])
                with tarfile.open(fileobj=io.BytesIO(member), mode="r:") as tar:
                    files = tar.getmembers()
                    self.assertEqual([f.name for f in files], [entry["path"]])
                    contents = tar.extractfile(files[0]).read()
                    self.assertEqual(hashlib.sha256(contents).hexdigest(), entry["sha256"])
                    self.assertEqual(len(contents), entry["size"])
            second = root / "again.tar.gz"
            self.assertEqual(entries, indexed_archive(source, second))
            self.assertEqual(data, second.read_bytes())

    def test_links_outside_the_runner_are_rejected(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            source = root / "source"
            source.mkdir()
            (root / "outside").write_text("private")
            (source / "link").symlink_to("../outside")
            with self.assertRaisesRegex(ValueError, "Non-relocatable"):
                indexed_archive(source, root / "runner.tar.gz")

    def test_only_an_intact_runner_from_the_same_sources_is_kept(self):
        target = build_runner.TARGETS["Darwin", "arm64"]

        def main(output):
            with patch.object(build_runner, "TARGETS", {(platform.system(), platform.machine()): target}), \
                    patch.object(sys, "argv", ["build_runner.py", str(output), "--url", "https://example.com/new"]), \
                    redirect_stdout(io.StringIO()), redirect_stderr(io.StringIO()):
                build_runner.main()

        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            (root / "source").mkdir()
            (root / "source/python3").write_text("interpreter")
            for case in ("same", "other sources", "damaged"):
                with self.subTest(case):
                    output = root / case
                    output.mkdir()
                    archive = output / "runner.tar.gz"
                    indexed_archive(root / "source", archive)
                    manifest = {"url": "https://example.com/old", "sha256": build_runner.digest(archive),
                                "sources_sha256": build_runner.sources_digest(target) if case != "other sources" else "0" * 64}
                    (output / "runtime.json").write_text(json.dumps(manifest))
                    if case == "damaged":
                        archive.write_bytes(archive.read_bytes()[:-1])
                    if case != "same":
                        self.assertRaises(SystemExit, main, output)
                        continue
                    main(output)
                    main(output)
                    self.assertEqual(json.loads((output / "runtime.json").read_text()),
                                     {**manifest, "url": "https://example.com/new"})
                    self.assertTrue((output / "boubou_speech_api.py").is_file())

    def test_the_mac_voice_editor_loads_from_the_files_it_ships(self):
        with tempfile.TemporaryDirectory() as temporary:
            build_runner.ship_app(Path(temporary), "darwin-arm64")
            subprocess.run([sys.executable, "-I", "-B", "-c", "import runpy, sys; runpy.run_path(sys.argv[1])",
                            Path(temporary, "mac.py")], check=True)
            self.assertEqual({p.name for p in Path(temporary).iterdir()}, {"clone.html", "mac.py", "boubou_speech_api.py"})

    def test_the_published_linux_runner_matches_its_sources(self):
        published = json.loads((build_runner.HERE / "runner-linux-x64.json").read_text())
        self.assertEqual(published["sources_sha256"], build_runner.sources_digest(build_runner.TARGETS["Linux", "x86_64"]))
