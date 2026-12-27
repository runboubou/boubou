"""Regression checks for the parts of the Windows desktop check that need no Windows."""
import ctypes
import errno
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
    EVENTS = ("started version=1", "quit")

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
        self.assertIn("size", self.refused(self.EVENTS * 10_000))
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
