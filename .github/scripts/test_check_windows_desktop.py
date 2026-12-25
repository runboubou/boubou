"""Regression checks for the parts of the Windows desktop check that need no Windows."""
import ctypes
import errno
import json
import os
from pathlib import Path
import subprocess  # Before the stubs: finding msvcrt makes it expect Windows.
import sys
import tempfile
import unittest
from urllib.request import Request, urlopen
from unittest.mock import MagicMock, patch

# The check loads these at import, and only Windows has them.
with patch.dict(sys.modules, _winapi=MagicMock(), msvcrt=MagicMock(), winreg=MagicMock()), \
        patch.object(ctypes, "WinDLL", create=True):
    import check_windows_desktop as desktop


def welcome(epoch, boot):
    return json.dumps([{"v": 1, "e": epoch, "s": 1, "t": "welcome", "b": boot}])


class RetryTests(unittest.TestCase):
    def test_only_a_new_welcome_for_the_same_epoch_ends_the_wait(self):
        with tempfile.TemporaryDirectory() as mailbox:
            reply = Path(mailbox, "to_game.json")
            reply.write_text(welcome("m4j0y1rb", "first"))
            game = desktop.Game(Path(mailbox), "m4j0y1rb")
            for what, text, ends in [
                ("missing", None, False),
                ("incomplete", "[", False),
                ("no messages", "[]", False),
                ("another epoch", welcome("p8d2w6mf", "second"), False),
                ("an empty boot", welcome("m4j0y1rb", ""), False),
                ("the original welcome", welcome("m4j0y1rb", "first"), False),
                ("a new welcome", welcome("m4j0y1rb", "second"), True),
            ]:
                with self.subTest(what):
                    reply.unlink(missing_ok=True)
                    if text:
                        reply.write_text(text)
                    self.assertEqual(game.welcomed_again(), ends)
            # The file can change between two reads, so each poll reads it once.
            with patch.object(game, "answer", side_effect=["first", None]):
                self.assertFalse(game.welcomed_again())


class PlayingTests(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.reply = Path(folder.name, "to_game.json")
        self.reply.write_text(welcome("t6z1b9hu", "first"))
        self.game = desktop.Game(Path(folder.name), "t6z1b9hu")

    def sent(self):
        with self.game.saying:
            lines = self.reply.with_name("to_boubou.txt").read_text().splitlines()
        return [json.loads(line) for line in lines]

    def test_a_reply_outlives_its_confirmation(self):
        turn = self.game.type("Hi.")
        self.reply.write_text(json.dumps([
            {"e": self.game.epoch, "s": s, "t": "say", "turn": turn, "text": text, "final": final}
            for s, text, final in [(2, "Hel", False), (3, "Hello.", True)]]))
        with self.game.playing():
            desktop.wait(lambda: self.sent()[-1].get("ack") == 3, "the game to confirm the reply")
            self.reply.write_text("[]")  # BouBou removes what is confirmed.
        self.assertEqual(self.game.reply(turn), "Hello.")
        self.assertIsNone(self.game.reply("g2"))

    def test_no_status_counts_a_turn_before_it_is_sent(self):
        say = self.game.say

        def report_before(**message):
            if message["t"] == "turn":
                self.game.play()  # BouBou would ignore a turn that this status counts.
            say(**message)

        with patch.object(self.game, "say", report_before):
            self.game.type("Hi.")
            self.game.play()
        self.assertEqual([(message["t"], message["gen"]) for message in self.sent()[1:]],
                         [("status", 0), ("turn", 1), ("status", 1)])


class SiteTests(unittest.TestCase):
    def test_it_sends_ranges_and_keeps_every_request(self):
        with tempfile.TemporaryDirectory() as pair:
            Path(pair, "runner.tar.gz").write_bytes(b"archive")
            Path(pair, "index.json").write_bytes(b"{}")
            with desktop.Site(Path(pair)) as site:
                archive, index, size, pin = site.release("0a").splitlines()
                self.assertEqual((size, pin, site.asked), ("2", "0a", []))
                with urlopen(index) as answer:
                    self.assertEqual((answer.status, answer.read()), (200, b"{}"))
                with urlopen(Request(archive, headers={"Range": "bytes=2-4"})) as answer:
                    self.assertEqual((answer.status, answer.headers["Content-Range"], answer.read()),
                                     (206, "bytes 2-4/7", b"chi"))
                self.assertEqual(site.asked, [("/index.json", None), ("/runner.tar.gz", "bytes=2-4")])


class ReportsTests(unittest.TestCase):
    def test_the_users_own_reports_come_back(self):
        for own in (True, False):
            with self.subTest(own=own), tempfile.TemporaryDirectory() as data, \
                    patch.dict(os.environ, LOCALAPPDATA=data):
                report = Path(data, "boubou/reports/game-link-1.txt")
                report.parent.parent.mkdir()
                if own:
                    report.parent.mkdir()
                    report.write_text("Mine.")
                with self.assertRaises(KeyError), desktop.no_reports() as folder:
                    self.assertFalse(folder.exists())
                    folder.mkdir()
                    raise KeyError
                left = [str(path.relative_to(data)) for path in sorted(Path(data).rglob("*"))]
                self.assertEqual(left, ["boubou", "boubou/reports", "boubou/reports/game-link-1.txt"]
                                 if own else ["boubou"])

    def test_reports_that_an_earlier_check_left_are_not_forgotten(self):
        with tempfile.TemporaryDirectory() as data, patch.dict(os.environ, LOCALAPPDATA=data):
            kept = Path(data, "boubou/reports-kept-by-check")
            kept.mkdir(parents=True)
            with self.assertRaisesRegex(AssertionError, "reports-kept-by-check"), \
                    desktop.no_reports():
                pass
            self.assertTrue(kept.is_dir())


class LogTests(unittest.TestCase):
    EVENTS = ("started version=1", "setup=Standby", "setup=Downloading { done: 0, total: 1 }", "setup=Ready",
              "phase=Preparing", "phase=Connected { sound: false }", "phase=Released",
              "runner=Loading profile=T1 version=00", "runner=Ended status=1",
              "runner=Ended status=71", "runner=Ended status=0", "trouble=Options",
              "trouble=Failed", "trouble=Model", "trouble=Damaged", "quit")

    def refused(self, lines, name="boubou.log"):
        with tempfile.TemporaryDirectory() as data:
            log = Path(data, "BouBou/logs", name)
            log.parent.mkdir(parents=True)
            log.write_text("".join(f"1.000 {line}\n" for line in lines), newline="\n")
            try:
                desktop.check_log(Path(data))
            except AssertionError as error:
                return str(error)
            return None

    def test_a_log_needs_each_event_a_limit_and_nothing_private(self):
        self.assertIsNone(self.refused(self.EVENTS))
        for event in self.EVENTS:
            with self.subTest(event):
                self.assertIn("must have", self.refused(e for e in self.EVENTS if e != event))
        for private in (*desktop.PRIVATE, r"C:\Users", "http://127.0.0.1"):
            with self.subTest(private):
                self.assertIn("must not have", self.refused([*self.EVENTS, private]))
        self.assertIn("size", self.refused(self.EVENTS * 1_000))
        self.assertIn("size", self.refused(self.EVENTS, "boubou.3.log"))


class WriterLockTests(unittest.TestCase):
    def test_only_a_held_lock_is_a_conflict(self):
        denied = PermissionError(errno.EACCES, "Permission denied")
        with tempfile.TemporaryDirectory() as data, patch.dict(os.environ, LOCALAPPDATA=data):
            with patch.object(desktop.msvcrt, "locking", side_effect=denied), \
                    self.assertRaises(BlockingIOError), desktop.another_boubou():
                self.fail("The lock is held")
            with patch.object(desktop.msvcrt, "locking", side_effect=OSError(errno.EBADF, "Bad")), \
                    self.assertRaises(OSError) as raised, desktop.another_boubou():
                self.fail("The lock cannot be tried")
            self.assertNotIsInstance(raised.exception, BlockingIOError)
            with patch("builtins.open", side_effect=denied), \
                    self.assertRaises(PermissionError), desktop.another_boubou():
                self.fail("The lock file cannot be opened")
            # A failed release must not look like a held lock, or it would hide a free one.
            with patch.object(desktop.msvcrt, "locking", side_effect=[None, denied]), \
                    self.assertRaises(PermissionError), desktop.another_boubou():
                raise AssertionError("The lock was free")
