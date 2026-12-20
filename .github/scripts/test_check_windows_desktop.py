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
