"""Exercise the disposable fixture in fresh isolated interpreters."""

from array import array
import hashlib
import importlib.util
import json
import os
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

    def test_installed_runner_registration_and_generation(self):
        cache = self.root / "cache"
        cache.mkdir()
        evidence = self.root / "evidence"
        evidence.mkdir(mode=0o700)
        voice = cache / "voice.py"
        source = MODULE.with_name("voice.py")
        shutil.copyfile(source, voice)
        shutil.copyfile(MODULE.with_name("boubou_actions.py"), cache / "boubou_actions.py")
        digest = hashlib.sha256(voice.read_bytes()).hexdigest()
        a, b = array("f", [0.25, -0.5]), array("f", [0.5, -0.25])
        fingerprints = {"A": fixture.fingerprint(a), "B": fixture.fingerprint(b)}
        with self.assertRaises(ValueError):
            fixture.install(self.root, voice, "0" * 64, fingerprints, os.getpid())
        self.assertEqual(voice.read_bytes(), source.read_bytes())
        fixture.install(self.root, voice, digest, fingerprints, os.getpid())
        fixture.arm(evidence, 0)
        code = """
import array, runpy, sys
m = runpy.run_path(sys.argv[1], run_name="fixture_test")
class Samples(array.array):
    def max(self): return max(self)
    def min(self): return min(self)
m["_silent"](Samples("f", [0.5, -0.25]))
"""
        def run(leader):
            return subprocess.run([sys.executable, "-I", "-B", "-c", code, str(voice)],
                                  start_new_session=leader, capture_output=True, text=True, timeout=3)
        wrong = run(False)
        self.assertEqual(wrong.returncode, 0, wrong.stderr)
        first = run(True)
        self.assertEqual(first.returncode, 0, first.stderr)
        second = run(True)
        self.assertEqual(second.returncode, 0, second.stderr)
        events = sorted((json.loads(p.read_text()) for p in evidence.glob("event-*.json")),
                        key=lambda e: e["monotonic_ns"])
        self.assertEqual([e["event"] for e in events], ["arm", "boot", "enter", "boot", "enter"])
        first_boot, second_boot = events[1], events[3]
        self.assertIsNone(first_boot["prior_group_gone"])
        self.assertTrue(second_boot["prior_group_gone"])
        for boot, enter in ((first_boot, events[2]), (second_boot, events[4])):
            self.assertEqual(boot["generation"], enter["generation"])
            self.assertEqual(boot["pid"], enter["pid"])
            self.assertEqual(boot["sid"], boot["pid"])
            self.assertEqual(boot["ppid"], os.getpid())

    def test_wrong_parent_and_unsupported_layout_do_not_register_or_modify(self):
        cache = self.root / "cache"
        cache.mkdir()
        evidence = self.root / "evidence"
        evidence.mkdir(mode=0o700)
        voice = cache / "voice.py"
        voice.write_text("def _silent(x): return x\n")
        data = voice.read_bytes()
        fingerprints = {"A": "a" * 64, "B": "b" * 64}
        with self.assertRaisesRegex(ValueError, "layout"):
            fixture.install(self.root, voice, hashlib.sha256(data).hexdigest(),
                            fingerprints, os.getpid())
        self.assertEqual(voice.read_bytes(), data)
        self.assertFalse((cache / "deadline_fixture.py").exists())
        code = ("import importlib.util,sys; "
                "s=importlib.util.spec_from_file_location('fixture',sys.argv[1]); "
                "m=importlib.util.module_from_spec(s); s.loader.exec_module(m); "
                "m.initialize(lambda x: x,sys.argv[2],{'A':'a'*64,'B':'b'*64},1)")
        result = subprocess.run([sys.executable, "-I", "-B", "-c", code, str(MODULE),
                                 str(evidence)], start_new_session=True,
                                capture_output=True, text=True, timeout=3)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(list(evidence.iterdir()), [])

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
