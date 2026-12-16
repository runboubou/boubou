"""Check the Windows owner handoff without starting a model or loading speech."""

import struct
import sys
import time
import unittest
from unittest.mock import patch

import boubou_runner


LUID = 2**63 + 42
KEY = b"ab" * 32
LINK = b"cd" * 16


def record(share=bytes(628), port=1, *, version=b"BBR1", luid=LUID, node=31, key=KEY, link=LINK):
    return struct.pack("<4sQBH64s32s628s", version, luid, node, port, key, link, share)


class HandoffTest(unittest.TestCase):
    def setUp(self):
        self.api = self.enterContext(patch.object(boubou_runner, "_winapi", create=True))

    def test_fragmented_record(self):
        data = record()
        self.api.PeekNamedPipe.side_effect = [(1, 0), (0, 0), (738, 0)]
        self.api.ReadFile.side_effect = [(data[:1], 0), (data[1:], 0)]
        self.assertEqual(boubou_runner._receive(42), (LUID, 31, 1, KEY, LINK.decode(), bytes(628)))

    def test_short_reads_do_not_reset_the_deadline(self):
        self.api.PeekNamedPipe.return_value = (1, 0)
        self.api.ReadFile.return_value = (b"B", 0)
        with patch.object(time, "monotonic", side_effect=[0, 1, 9, 10]), self.assertRaises(TimeoutError):
            boubou_runner._receive(42)
        self.assertEqual(self.api.ReadFile.call_count, 2)

    def test_invalid_records(self):
        for data in (
            record(version=b"BBR2"), record(luid=0), record(node=32), record(port=0),
            record(key=b"F" * 64), record(key=KEY[:-1]), record(link=LINK[:-1]),
            record(link=b"\xff" * 32), record() + b"x",
        ):
            self.api.PeekNamedPipe.return_value = (len(data), 0)
            self.api.ReadFile.return_value = (data, 0)
            with self.assertRaises(ValueError):
                boubou_runner._receive(42)

    def test_only_one_decimal_handle(self):
        for args in ([], ["0"], ["-1"], ["+5"], ["1_0"], [" 8"], ["８"], [str(2**64)], ["12", "other"]):
            with patch.object(sys, "argv", ["boubou_runner", *args]), self.assertRaises(ValueError):
                boubou_runner.main()
