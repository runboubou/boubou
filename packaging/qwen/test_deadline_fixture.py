"""Exercise the disposable fixture in fresh isolated interpreters."""

from array import array
import importlib.util
import json
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time
import unittest


MODULE = Path(__file__).with_name("deadline_fixture.py")
spec = importlib.util.spec_from_file_location("deadline_fixture", MODULE)
fixture = importlib.util.module_from_spec(spec)
spec.loader.exec_module(fixture)

CHILD = r'''
import array, importlib.util, json, pathlib, sys
root = pathlib.Path(sys.argv[1])
spec = importlib.util.spec_from_file_location("deadline_fixture", root / "deadline_fixture.py")
m = importlib.util.module_from_spec(spec)
spec.loader.exec_module(m)
a = array.array("f", [0.25, -0.5])
b = array.array("f", [0.5, -0.25])
wrapped = m.wrap(lambda samples: False, root, {"A": m.fingerprint(a), "B": m.fingerprint(b)}, int(sys.argv[2]))
print("ready", flush=True)
print(wrapped(a if sys.argv[3] == "A" else b), flush=True)
'''


class FixtureTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        shutil.copyfile(MODULE, self.root / MODULE.name)

    def events(self):
        return sorted((json.loads(path.read_text()) for path in self.root.glob("event-*.json")),
                      key=lambda event: event["monotonic_ns"])

    def child(self, generation, label):
        process = subprocess.Popen([sys.executable, "-I", "-B", "-c", CHILD, str(self.root),
                                    str(generation), label], stdout=subprocess.PIPE,
                                   stderr=subprocess.PIPE, text=True)
        self.addCleanup(self.stop, process)
        self.assertEqual(process.stdout.readline().strip(), "ready")
        return process

    @staticmethod
    def stop(process):
        if process.poll() is None:
            process.kill()
        process.communicate()

    def wait_for_event(self, kind):
        deadline = time.monotonic() + 3
        while time.monotonic() < deadline:
            if any(event["event"] == kind for event in self.events()):
                return
            time.sleep(0.01)
        self.fail("event not recorded: " + kind)

    def test_release_and_single_claim_across_fresh_generations(self):
        fixture.arm(self.root, 0)
        first = self.child(1, "A")
        self.wait_for_event("enter")
        deadline = time.monotonic() + 3
        while not (self.root / "claimed").exists() and time.monotonic() < deadline:
            time.sleep(0.01)
        self.assertTrue((self.root / "claimed").exists())
        self.assertIsNone(first.poll())
        second = self.child(2, "A")
        self.assertEqual(second.communicate(timeout=3)[0].strip(), "False")
        other = self.child(2, "B")
        self.assertEqual(other.communicate(timeout=3)[0].strip(), "False")
        (self.root / "release").touch()
        self.assertEqual(first.communicate(timeout=3)[0].strip(), "False")
        events = self.events()
        self.assertEqual([e["event"] for e in events], ["arm", "enter", "enter", "enter", "release"])
        self.assertEqual([(e["generation"], e["fixture"]) for e in events[1:]],
                         [(1, "A"), (2, "A"), (2, "B"), (1, "A")])
        self.assertEqual(events[1]["pid"], first.pid)
        self.assertEqual(events[2]["pid"], second.pid)
        self.assertTrue(all(set(e) == {"event", "generation", "pid", "fixture", "monotonic_ns"} for e in events))
        self.assertEqual(len({e["monotonic_ns"] for e in events}), len(events))
        with self.assertRaises(FileExistsError):
            fixture.arm(self.root, 0)

    def test_watchdog_fails_closed_and_unmatched_or_silent_pass_through(self):
        a, b = array("f", [0.25, -0.5]), array("f", [0.5, -0.25])
        digests = {"A": fixture.fingerprint(a), "B": fixture.fingerprint(b)}
        clock = iter([0, 1])
        wrapped = fixture.wrap(lambda samples: False, self.root, digests, 1,
                               watchdog=1, clock=lambda: next(clock))
        self.assertFalse(wrapped(a))  # preflight is never held
        fixture.arm(self.root, 0)
        self.assertFalse(wrapped(array("f", [0.75])))
        self.assertTrue(fixture.wrap(lambda samples: True, self.root, digests, 1)(a))
        with self.assertRaisesRegex(RuntimeError, "watchdog"):
            wrapped(a)
        self.assertEqual([e["event"] for e in self.events()], ["arm", "enter", "watchdog"])
        self.assertGreater(fixture.WATCHDOG_SECONDS, 11 + 360 + 20)


if __name__ == "__main__":
    unittest.main()
