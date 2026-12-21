"""Disposable recognition probe; copy beside voice.py only in a private assay workspace.

The controller supplies SHA-256 digests of the two decoded, native float32 sample
arrays. It arms after preflight and creates ``release`` only for the connected
scenario. A claimed hold never succeeds merely because its watchdog expired.
"""

import ast
import hashlib
import json
import os
from pathlib import Path
import shutil
import stat
import time
import uuid

# Longer than the disconnect observation, recovery and owned-process cleanup budgets.
WATCHDOG_SECONDS = 600


def install(workspace, voice, expected_sha256, fingerprints):
    """Instrument the receipt-verified voice.py in the staged native candidate."""
    workspace, voice = Path(workspace), Path(voice)
    candidate, evidence = workspace / "candidate", workspace / "evidence"
    if (not workspace.is_absolute() or workspace.resolve() != workspace
            or not candidate.is_dir() or candidate.resolve() != candidate
            or candidate.stat().st_mode & 0o077
            or not evidence.is_dir() or evidence.resolve() != evidence
            or evidence.stat().st_mode & 0o077
            or not voice.is_absolute() or voice.resolve() != voice
            or voice.name != "voice.py" or voice.parent.name != "qwen"
            or voice.parent.parent.parent != candidate
            or not stat.S_ISREG(voice.lstat().st_mode)
            or voice.stat().st_nlink != 1):
        raise ValueError("not a private disposable runner")
    data = voice.read_bytes()
    if hashlib.sha256(data).hexdigest() != expected_sha256:
        raise ValueError("voice receipt mismatch")
    # Validate the fingerprints before changing either file.
    wrap(lambda samples: False, evidence, fingerprints, "validation")
    text = data.decode("utf-8")
    tree = ast.parse(text)
    definitions = [n for n in tree.body if isinstance(n, ast.FunctionDef) and n.name == "_silent"]
    loader = [n for n in tree.body if isinstance(n, ast.FunctionDef) and n.name == "local_module"]
    calls = [n for n in ast.walk(tree) if isinstance(n, ast.Call)
             and isinstance(n.func, ast.Name) and n.func.id == "_silent"]
    marker = 'if __name__ == "__main__":'
    if (len(definitions) != 1 or len(loader) != 1 or len(calls) != 2
            or text.count(marker) != 1 or not isinstance(tree.body[-1], ast.If)
            or tree.body[-1].lineno != text[:text.index(marker)].count("\n") + 1):
        raise ValueError("unsupported voice call layout")
    helper = voice.with_name("deadline_fixture.py")
    with helper.open("xb") as target, Path(__file__).open("rb") as source:
        shutil.copyfileobj(source, target)
    setup = ("# Disposable deadline fixture, installed before the entry point.\n"
             "_deadline_fixture = local_module('deadline_fixture')\n"
             f"_silent = _deadline_fixture.initialize(_silent, {str(evidence)!r}, "
             f"{fingerprints!r})\n\n")
    try:
        voice.write_text(text.replace(marker, setup + marker), encoding="utf-8")
    except BaseException:
        helper.unlink()
        raise


def initialize(original, directory, fingerprints):
    """Register a runner process-group leader directly parented by its CLI session leader."""
    pid, parent, sid = os.getpid(), os.getppid(), os.getsid(0)
    if os.getpgrp() != pid or parent != sid or sid == pid:
        return original
    directory = Path(directory)
    prior = []
    for path in directory.glob("event-*.json"):
        event = json.loads(path.read_text(encoding="ascii"))
        if event.get("event") == "boot":
            prior.append(event)
    previous = max(prior, key=lambda event: event["monotonic_ns"], default=None)
    gone = None
    if previous is not None:
        try:
            os.killpg(previous["pid"], 0)
        except ProcessLookupError:
            gone = True
        except PermissionError:
            gone = False
        else:
            gone = False
    generation = uuid.uuid4().hex
    _event(directory, "boot", generation, None, ppid=parent,
           sid=sid, prior_group_gone=gone)
    return wrap(original, directory, fingerprints, generation)


def fingerprint(samples):
    """Hash the exact decoded one-dimensional float32 samples without copying them."""
    view = memoryview(samples)
    if view.ndim != 1 or view.format != "f" or not view.c_contiguous:
        return None
    return hashlib.sha256(view.cast("B")).hexdigest()


def _event(directory, kind, generation, label, **extra):
    event = {"event": kind, "generation": generation, "pid": os.getpid(),
             "fixture": label, "monotonic_ns": time.monotonic_ns(), **extra}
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
