"""Checks of the parts of the Mac update proof that need no Mac."""
import contextlib
import fcntl
import io
import json
import os
from pathlib import Path
import plistlib
import re
import shutil
import subprocess
import sys
import tempfile
import time
from types import SimpleNamespace
import unittest
from unittest.mock import MagicMock, patch
from urllib.error import HTTPError
from urllib.request import ProxyHandler, build_opener
import xml.etree.ElementTree as ET

import check_mac_updates as proof

ROOT = Path(__file__).resolve().parents[2]
SPARKLE = "{http://www.andymatuschak.org/xml-namespaces/sparkle}"


class CaseTests(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name).resolve()
        lab = SimpleNamespace(root=self.root, end=time.monotonic() + 60, sign=self.sign)
        self.case = proof.Case(lab, "Feed: altered", {})
        self.case.__enter__()
        self.addCleanup(self.case.__exit__)

    @staticmethod
    def sign(path):
        if path.suffix == ".xml":
            path.write_text(path.read_text() + "<!-- signature -->")
        return "c2lnbmF0dXJl"

    def log(self, text):
        with open(self.case.state / "events.jsonl", "a") as file:
            file.write(text)

    def test_events_are_read_once_and_never_half_written(self):
        ready = {"event": "ready", "pid": 7, "version": proof.A, "settings": proof.SETTINGS}
        self.assertIsNone(self.case.next("ready"))
        self.log('{"event": "found"}\n' + json.dumps(ready))
        self.assertIsNone(self.case.next("ready"))
        self.log("\n")
        self.assertEqual(self.case.next("ready"), ready)
        self.assertEqual(self.case.pid, 7)
        self.assertIsNone(self.case.next("ready"))

    def test_an_update_that_ends_unasked_stops_the_wait(self):
        ended = '{"event": "ended", "codes": [1001]}\n'
        self.log(ended)
        with self.assertRaisesRegex(AssertionError, "1001"):
            self.case.expect("ready", limit=30)
        self.log(ended)
        self.assertEqual(self.case.result()["codes"], [1001])

    def test_an_app_without_its_settings_is_not_ready(self):
        self.log('{"event": "ready", "pid": 7, "settings": ""}\n')
        with self.assertRaisesRegex(AssertionError, "settings"):
            self.case.next("ready")

    def test_waiting_has_a_deadline_for_each_step_and_for_the_whole_run(self):
        with self.assertRaisesRegex(AssertionError, "Timed out waiting for nothing"):
            self.case.wait(lambda: False, "nothing", limit=0.01)
        self.case.lab.end = 0
        with self.assertRaisesRegex(AssertionError, "Timed out"):
            self.case.wait(lambda: False, "nothing")

    def test_only_its_own_processes_are_ended(self):
        # macOS framework Python relaunches with a different argv[0]. Keep the test's path visible to ps.
        own = subprocess.Popen([self.case.app / "Proof"], executable="/bin/cat", stdin=subprocess.PIPE)
        other = subprocess.Popen([self.root / "other/Proof"], executable="/bin/cat", stdin=subprocess.PIPE)
        for child in own, other:
            self.addCleanup(child.communicate)
            self.addCleanup(child.kill)
        self.case.wait(lambda: own.pid in self.case.processes(), "the program", limit=10)
        self.assertFalse(self.case.end(other.pid))
        self.assertIsNone(other.poll())
        self.assertTrue(self.case.end(own.pid))
        self.assertEqual(own.wait(10), -9)

    def test_a_switch_without_a_restart_by_sparkle_is_a_finding(self):
        case, ready = self.case, {"event": "ready", "pid": 7, "version": proof.B, "settings": proof.SETTINGS}
        info = case.app / "Contents/Info.plist"
        info.parent.mkdir(parents=True)
        info.write_bytes(plistlib.dumps({"CFBundleVersion": proof.B}))
        case.new_digest = proof.digest(case.app)

        def start(*_):
            self.log(json.dumps(ready) + "\n")

        with patch.multiple(case, stage=lambda: 8, settle=lambda: None, processes=dict), \
                patch.object(proof.os, "kill") as kill, patch.object(proof, "READY", 0), \
                patch.object(proof, "run", side_effect=start) as opened:
            with self.assertRaisesRegex(proof.Finding, "did not start B"):
                proof.installer_ends_late(case)
            kill.assert_called_once_with(8, proof.signal.SIGKILL)
            opened.assert_called_once()
            start()  # As if Sparkle did it.
            self.assertIn("Sparkle started it", proof.installer_ends_late(case))
            opened.assert_called_once()

    def published(self, **changes):
        app = self.root / "Proof.app"
        app.with_suffix(".zip").write_bytes(b"0123456789")
        self.case.publish(app, **changes)
        files = self.case.feed.files
        return files["/appcast.xml"].decode(), files["/Proof.zip"]

    def test_a_feed_is_altered_after_it_was_signed(self):
        signed, archive = self.published(channel=proof.CHANNEL)
        altered, same = self.published(channel=proof.CHANNEL, alter_feed=True)
        self.assertEqual(altered, signed.replace(proof.CHANNEL, ""))
        self.assertNotEqual(altered, signed)
        self.assertEqual((archive, same), (b"0123456789", b"0123456789"))
        with self.assertRaisesRegex(AssertionError, "no channel"):
            self.published(alter_feed=True)

    def test_an_altered_archive_keeps_its_length_and_the_feed(self):
        good = self.published()
        bad = self.published(alter_archive=True)
        self.assertEqual(bad[0], good[0])
        self.assertEqual(len(bad[1]), len(good[1]))
        self.assertEqual(sum(a != b for a, b in zip(bad[1], good[1])), 1)

    def test_the_feed_is_local_and_an_app_can_connect_during_a_download(self):
        self.published()
        feed = self.case.feed
        self.assertEqual(feed.server_address[0], "127.0.0.1")
        feed.before_archive = self.case.connect
        urlopen = build_opener(ProxyHandler({})).open
        urlopen(feed.url("/appcast.xml"), timeout=10).read()
        self.assertIsNone(self.case.link)
        for _ in range(2):  # Connects only once.
            self.assertEqual(urlopen(feed.url("/Proof.zip"), timeout=10).read(), b"0123456789")
        with open(self.case.state / "connection.lock") as app:
            with self.assertRaises(BlockingIOError):
                fcntl.flock(app, fcntl.LOCK_EX | fcntl.LOCK_NB)
            self.case.disconnect()
            fcntl.flock(app, fcntl.LOCK_EX | fcntl.LOCK_NB)
        with self.assertRaises(HTTPError) as missing:
            urlopen(feed.url("/other"), timeout=10)
        missing.exception.close()
        self.assertEqual(feed.requests, ["/appcast.xml", "/Proof.zip", "/Proof.zip", "/other"])


class PieceTests(unittest.TestCase):
    def test_the_feed_says_what_it_offers(self):
        text = proof.appcast("http://127.0.0.1:1/a.zip?b=1&c=2", "1.2", 10, "c2ln", proof.CHANNEL, "Mon, 01 Jan 2001")
        item = ET.fromstring(text.encode()).find("channel/item")
        self.assertEqual(item.find(f"{SPARKLE}version").text, "1.2")
        self.assertEqual(item.find(f"{SPARKLE}channel").text, "beta")
        self.assertEqual(item.find("pubDate").text, "Mon, 01 Jan 2001")
        self.assertEqual(item.find("enclosure").attrib, {
            "url": "http://127.0.0.1:1/a.zip?b=1&c=2", "length": "10", "type": "application/octet-stream",
            f"{SPARKLE}edSignature": "c2ln"})
        plain = ET.fromstring(proof.appcast("u", "1.2", 10, "c2ln").encode())
        self.assertIsNone(plain.find(f"channel/item/{SPARKLE}channel"))

    def test_a_digest_sees_every_change(self):
        with tempfile.TemporaryDirectory() as folder:
            app = Path(folder, "app")
            app.mkdir()
            (app / "program").write_text("one")
            (app / "program").chmod(0o755)
            (app / "link").symlink_to("program")
            before = proof.digest(app)
            shutil.copytree(app, Path(folder, "copy"), symlinks=True)
            self.assertEqual(proof.digest(Path(folder, "copy")), before)
            changes = [lambda: (app / "program").write_text("two"), lambda: (app / "program").chmod(0o644),
                       lambda: (app / "empty").mkdir(), lambda: (app / "link").unlink(),
                       lambda: (app / "link").symlink_to("empty")]
            seen = {before}
            for change in changes:
                change()
                seen.add(proof.digest(app))
            self.assertEqual(len(seen), 1 + len(changes))

    def test_only_programs_from_the_folder_count(self):
        listing = ("    1 /sbin/launchd\n  812 /tmp/x/a/Proof.app/Contents/MacOS/Proof\n"
                   " 9813 /tmp/x/a/Autoupdate dev.boubou /Users/me me 0\n  814 /tmp/x/ab/Proof\n"
                   "  815 open /tmp/x/a/Proof.app\n")
        self.assertEqual(list(proof.processes_in(listing, Path("/tmp/x/a"))), [812, 9813])

    def test_a_failed_signature_never_shows_the_key(self):
        with tempfile.TemporaryDirectory() as folder:
            tool = Path(folder, "bin/sign_update")
            tool.parent.mkdir()
            tool.write_text("#!/bin/sh\nread key\necho \"ERROR! $key\"\necho \"$key\" >&2\nexit 1\n")
            tool.chmod(0o755)
            lab = SimpleNamespace(sparkle=Path(folder), key="secret")
            output = io.StringIO()
            with contextlib.redirect_stdout(output), contextlib.redirect_stderr(output):
                with self.assertRaises(AssertionError) as failed:
                    proof.Lab.sign(lab, Path(folder, "Proof.zip"))
            self.assertIn("failed with 1", str(failed.exception))
            self.assertNotIn("secret", str(failed.exception) + output.getvalue())


class ResultTests(unittest.TestCase):
    def offer(self, event):
        case = MagicMock(pid=7)
        case.result.return_value = event
        case.processes.return_value = {7: "Proof"}
        return case, lambda: proof.bad_feed(proof.VALIDATION, alter_archive=True)(case)

    def test_a_refusal_counts_only_for_its_reason_and_with_a_working_control(self):
        case, check = self.offer({"event": "ended", "codes": [4005, 3002]})
        self.assertIn("error 3002", check())
        case.unchanged.assert_called_once_with()
        case.update.assert_called_once_with()
        case.update.side_effect = AssertionError("B did not start")
        with self.assertRaisesRegex(AssertionError, "B did not start"):
            check()
        _, check = self.offer({"event": "ended", "codes": [2001]})
        with self.assertRaisesRegex(AssertionError, "Expected Sparkle error 3002"):
            check()

    def test_an_accepted_bad_feed_is_a_finding(self):
        _, check = self.offer({"event": "ready", "version": "1.2"})
        with self.assertRaisesRegex(proof.Finding, "installed 1.2"):
            check()

    def results(self, *outcomes):
        def prove(_, outcome, __):
            if isinstance(outcome, Exception):
                raise outcome
            return outcome
        cases = [(str(number), outcome, known, {}) for number, (outcome, known) in enumerate(outcomes)]
        with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
            return proof.prove_all(cases, prove)

    def test_a_finding_is_never_a_pass(self):
        results = self.results(("good", False), (proof.Finding("a"), True), (proof.Finding("b"), False),
                               (AssertionError("c"), True))
        self.assertEqual([result[1:] for result in results],
                         [("pass", "good"), ("finding", "a"), ("NEW FINDING", "b"), ("FAILED", "c")])

    def test_nothing_else_runs_when_no_update_works(self):
        self.assertEqual(len(self.results((AssertionError("c"), False), ("good", False))), 1)

    def test_the_table_stays_one_line_per_case(self):
        self.assertEqual(proof.table([("A | B", "pass", "one\ntwo")]).splitlines()[2:], ["| A \\| B | pass | one two |"])

    def test_only_known_findings_let_the_job_pass(self):
        with tempfile.TemporaryDirectory() as folder:
            info = Path(folder, "Sparkle.framework/Resources/Info.plist")
            info.parent.mkdir(parents=True)
            info.write_bytes(plistlib.dumps({"CFBundleShortVersionString": "2.0"}))
            summary = Path(folder, "summary.md")
            for results, status in [
                (["pass", "finding"], 0), (["pass", "NEW FINDING"], 1), (["pass", "FAILED"], 1), (["pass"], 1),
            ]:
                results = [("name", result, "detail") for result in results]
                with self.subTest(results), patch.object(proof, "CASES", [None, None]), \
                        patch.object(proof, "Lab"), patch.object(proof, "prove_all", return_value=results), \
                        patch.dict(os.environ, RUNNER_TEMP=folder, GITHUB_STEP_SUMMARY=str(summary)), \
                        patch.object(sys, "argv", ["proof", folder]), contextlib.redirect_stdout(io.StringIO()):
                    self.assertEqual(proof.main(), status)
            self.assertEqual(summary.read_text().count("| name | finding | detail |"), 1)

    def test_every_case_has_its_own_folder_and_bundle_id(self):
        names = [name for name, *_ in proof.CASES]
        with tempfile.TemporaryDirectory() as folder:
            ids = {proof.Case(SimpleNamespace(root=Path(folder)), name, {}).id for name in names}
        self.assertEqual(len(ids), len(names))
        for value in ids:
            self.assertRegex(value, r"\A[a-z0-9.-]+\Z")


class WorkflowTests(unittest.TestCase):
    def test_it_runs_by_hand_or_for_its_own_files_with_a_pinned_sparkle(self):
        workflow = (ROOT / ".github/workflows/mac-updates.yml").read_text()
        self.assertIn("\n  workflow_dispatch:\n", workflow)
        self.assertNotIn("\n  push:", workflow)
        paths = re.findall(r"^      - '(.+)'$", workflow, re.M)
        self.assertEqual(len(paths), 4)
        for path in paths:
            self.assertTrue((ROOT / path).is_file(), path)
        self.assertIn("\npermissions:\n  contents: read\n", workflow)
        self.assertNotIn("secrets.", workflow)
        self.assertRegex(workflow, r"\n  SPARKLE: 2\.\d+\.\d+\n  SPARKLE_SHA256: [0-9a-f]{64}\n")
        for action in re.findall(r"uses: (\S+)", workflow):
            self.assertRegex(action, r"@[0-9a-f]{40}\Z")


if __name__ == "__main__":
    unittest.main()
