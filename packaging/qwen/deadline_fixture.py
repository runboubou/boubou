"""Disposable recognition probe; copy beside voice.py only in a private assay workspace.

The controller supplies SHA-256 digests of the two decoded, native float32 sample
arrays. It arms after preflight and creates ``release`` only for the connected
scenario. A claimed hold never succeeds merely because its watchdog expired.
"""

import hashlib
import json
import os
from pathlib import Path
import time
import uuid

# Longer than the disconnect observation, recovery and owned-process cleanup budgets.
WATCHDOG_SECONDS = 600


def fingerprint(samples):
    """Hash the exact decoded one-dimensional float32 samples without copying them."""
    view = memoryview(samples)
    if view.ndim != 1 or view.format != "f" or not view.c_contiguous:
        return None
    return hashlib.sha256(view.cast("B")).hexdigest()


def _event(directory, kind, generation, label):
    event = {"event": kind, "generation": generation, "pid": os.getpid(),
             "fixture": label, "monotonic_ns": time.monotonic_ns()}
    # Each complete event has its own exclusive file; readers never see partial JSON.
    temporary = directory / (".event-" + uuid.uuid4().hex)
    target = directory / ("event-" + uuid.uuid4().hex + ".json")
    with temporary.open("x", encoding="ascii") as stream:
        json.dump(event, stream, separators=(",", ":"))
    os.replace(temporary, target)


def arm(directory, generation):
    """Arm once after preflight, recording the controller's sanitized event."""
    directory = Path(directory)
    with (directory / "armed").open("x", encoding="ascii"):
        _event(directory, "arm", generation, "A")


def wrap(original, directory, fingerprints, generation, *, watchdog=WATCHDOG_SECONDS,
         clock=time.monotonic, sleep=time.sleep):
    """Wrap _silent in the temporary runner, preserving all non-fixture behavior."""
    directory = Path(directory)
    if (set(fingerprints) != {"A", "B"} or fingerprints["A"] == fingerprints["B"]
            or any(not isinstance(value, str) or len(value) != 64
                   or any(c not in "0123456789abcdef" for c in value)
                   for value in fingerprints.values())):
        raise ValueError("invalid fixture fingerprints")
    by_digest = {value: key for key, value in fingerprints.items()}

    def silent(samples):
        result = original(samples)
        if result:
            return result
        label = by_digest.get(fingerprint(samples))
        if label is None or not (directory / "armed").exists():
            return result
        _event(directory, "enter", generation, label)
        if label != "A":
            return result
        try:
            fd = os.open(directory / "claimed", os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        except FileExistsError:
            return result
        os.close(fd)
        deadline = clock() + watchdog
        while True:
            if clock() >= deadline:
                _event(directory, "watchdog", generation, label)
                raise RuntimeError("fixture hold watchdog expired")
            if (directory / "release").exists():
                _event(directory, "release", generation, label)
                return result
            sleep(min(0.05, max(0, deadline - clock())))

    return silent
