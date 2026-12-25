#!/usr/bin/env python3
"""Check that a packaged service gives up on a held transcription and recovers."""

import argparse
import array
import hashlib
import http.client
import io
import json
import os
from pathlib import Path, PurePosixPath
import re
import select
import signal
import socket
import stat
import sys
import tempfile
import time
import wave

import deadline_fixture as fixture
import smoke_native_cli as native
import smoke_speech_api as speech
import smoke_transcription_api as shared

require = shared.require

# The gateway's limit for one recognition, in seconds.
DEADLINE = 300


def fixture_wav(path):
    """Read a short mono PCM16 fixture and fingerprint its decoded float32 samples."""
    require(shared.regular(path), "fixture is not a regular file")
    with path.open("rb") as stream:
        data = stream.read(shared.MAX_WAV + 1)
    require(0 < len(data) <= shared.MAX_WAV, "invalid fixture size")
    try:
        with wave.open(io.BytesIO(data), "rb") as wav:
            require(wav.getnchannels() == 1 and wav.getsampwidth() == 2
                    and wav.getframerate() == 16000 and wav.getcomptype() == "NONE",
                    "fixture must be mono PCM16 at 16 kHz")
            frames = wav.getnframes()
            require(0 < frames < 25 * 16000, "invalid fixture duration")
            pcm = wav.readframes(frames)
            require(len(pcm) == frames * 2, "truncated fixture")
    except (wave.Error, EOFError):
        raise shared.SmokeError("invalid WAV fixture") from None
    samples = array.array("h")
    samples.frombytes(pcm)
    if os.sys.byteorder != "little":
        samples.byteswap()
    require(any(abs(sample) > 32 for sample in samples), "silent fixture")
    decoded = array.array("f", (sample / 32768.0 for sample in samples))
    return data, hashlib.sha256(decoded.tobytes()).hexdigest()


def full_models(manifest, profile):
    """Select the same profile-owned and unowned files as full preparation."""
    require(isinstance(manifest, list), "invalid model manifest")
    selected = {}
    for item in manifest:
        require(isinstance(item, dict), "invalid model record")
        owner, owners = item.get("profile"), item.get("profiles", [])
        require(owner is None or isinstance(owner, str), "invalid model profile")
        require(isinstance(owners, list) and all(isinstance(value, str) for value in owners), "invalid model profiles")
        if (owner is not None and owner != profile) or (owners and profile not in owners):
            continue
        path, size, digest = item.get("path"), item.get("size"), item.get("sha256")
        require(isinstance(path, str) and path and not PurePosixPath(path).is_absolute()
                and all(part not in ("", ".", "..") for part in path.split("/"))
                and "\\" not in path and not any(ord(c) < 32 or ord(c) == 127 for c in path), "unsafe model path")
        require(path not in selected and type(size) is int and size > 0
                and isinstance(digest, str) and re.fullmatch(r"[0-9a-f]{64}", digest), "invalid or duplicate model receipt")
        selected[path] = (size, digest)
    require(selected, "no model files selected")
    return selected


def copy_verified(source, destination, size, digest):
    """Copy a regular file, hashing the copied bytes against its receipt."""
    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0)
    fd = os.open(source, flags)
    try:
        require(stat.S_ISREG(os.fstat(fd).st_mode), "source is not a regular file")
        checksum = hashlib.sha256()
        copied = 0
        with os.fdopen(fd, "rb", closefd=False) as src, destination.open("xb") as dst:
            while block := src.read(1024 * 1024):
                copied += len(block)
                require(copied <= size, "source size mismatch")
                checksum.update(block)
                dst.write(block)
        require(copied == size and checksum.hexdigest() == digest, "source size or digest mismatch")
    finally:
        os.close(fd)


def stage(archive, runner, seed, workspace, *, platform, version, source, manifest_digests, mode):
    """Verify a candidate and stage its runner and selected seed files in a fresh workspace."""
    require(mode in ("transcription", "full"), "invalid service mode")
    require(platform in ("darwin-arm64", "linux-x64"), "unsupported candidate platform")
    require(len(manifest_digests) == 2 and all(isinstance(d, str) and re.fullmatch(r"[0-9a-f]{64}", d) for d in manifest_digests), "both manifest digests are required")
    require(workspace.is_absolute() and workspace.is_dir() and not workspace.is_symlink()
            and not any(workspace.iterdir()), "workspace must be a fresh real directory")
    require(seed.is_absolute() and seed.is_dir() and not seed.is_symlink(), "seed must be a real directory")
    candidate_dir = workspace / "candidate"
    candidate_dir.mkdir(mode=0o700)
    candidate = native.verify(archive, candidate_dir, platform, version, source, manifest_digests)
    runtime = (shared.read_json(candidate / "qwen/runtime.json") if mode == "full"
               else shared.selected_runner(candidate / "qwen", platform))
    manifest = shared.read_json(candidate / "qwen/models.json")
    profile = shared.PROFILE if platform == "darwin-arm64" and mode == "transcription" else shared.LINUX_PROFILE
    if mode == "full":
        models = full_models(manifest, profile)
    elif platform == "darwin-arm64":
        models = shared.selected_models(manifest, receipts=True)
    else:
        models = shared.linux_selected_models(manifest)
    cache = workspace / "cache"
    cache.mkdir(mode=0o700)
    shared.cold_cache(cache, runtime, platform=platform)
    runner_target = cache / "qwen" / "runtimes" / runtime["sha256"] / "runner.tar.gz"
    runner_target.parent.mkdir(parents=True)
    copy_verified(runner, runner_target, runtime["size"], runtime["sha256"])
    seed_qwen = seed / "qwen"
    require(stat.S_ISDIR(seed_qwen.lstat().st_mode), "seed qwen directory is not real")
    for relative, (size, digest) in models.items():
        current = seed_qwen
        for part in relative.split("/")[:-1]:
            current = current / part
            require(stat.S_ISDIR(current.lstat().st_mode), "model path contains a symlink or non-directory")
        target = cache / "qwen" / relative
        target.parent.mkdir(parents=True, exist_ok=True)
        copy_verified(current / relative.split("/")[-1], target, size, digest)
    for name in ("home", "work", "voices", "tmp", "evidence"):
        (workspace / name).mkdir(mode=0o700)
    return candidate, cache, profile


def events(directory):
    result = []
    for path in directory.glob("event-*.json"):
        event = json.loads(path.read_text(encoding="ascii"))
        require(isinstance(event, dict) and type(event.get("monotonic_ns")) is int,
                "invalid fixture event")
        result.append(event)
    return sorted(result, key=lambda event: event["monotonic_ns"])


def trace(directory, cli_pid):
    records = events(directory)
    boots = [item for item in records if item["event"] == "boot"]
    require(all(item.get("ppid") == cli_pid and item.get("sid") == cli_pid
                and type(item.get("pid")) is int and item["pid"] > 1 for item in boots),
            "invalid worker identity")
    require(len({item["generation"] for item in boots}) == len(boots), "duplicate generation")
    require(len({item["pid"] for item in boots}) == len(boots), "duplicate worker group")
    return records, boots


def wait_event(directory, cli_pid, kind, deadline):
    while time.monotonic() < deadline:
        records, boots = trace(directory, cli_pid)
        matches = [item for item in records if item["event"] == kind]
        if matches:
            return matches, boots
        time.sleep(0.05)
    raise shared.SmokeError("fixture event timed out")


def post(port, key, wav):
    boundary = b"boubou-deadline-fixture"
    body = (b"--" + boundary + b'\r\nContent-Disposition: form-data; name="file"; filename="fixture.wav"\r\n'
            b"Content-Type: audio/wav\r\n\r\n" + wav + b"\r\n--" + boundary + b"--\r\n")
    request = (b"POST /v1/audio/transcriptions HTTP/1.1\r\nHost: 127.0.0.1\r\n"
               + b"Authorization: Bearer " + key.encode("ascii") + b"\r\n"
               + b"Content-Type: multipart/form-data; boundary=" + boundary + b"\r\n"
               + b"Content-Length: " + str(len(body)).encode("ascii")
               + b"\r\nConnection: close\r\n\r\n" + body)
    sock = socket.create_connection(("127.0.0.1", port), timeout=10)
    try:
        sock.sendall(request)
        return sock
    except BaseException:
        sock.close()
        raise


def no_reply(sock):
    readable, _, _ = select.select([sock], [], [], 0)
    require(not readable, "held request returned headers or EOF")


def response(sock, deadline):
    """The text of a transcription."""
    value = reply(sock, deadline, 200)
    require(isinstance(value.get("text"), str), "invalid transcription response")
    return value["text"]


def timed_out(sock, deadline):
    """The gateway's one answer to a recognition that took too long."""
    error = reply(sock, deadline, 504).get("error")
    require(isinstance(error, dict) and error.get("code") == "runner_timeout", "unexpected timeout answer")


def reply(sock, deadline, status):
    data = bytearray()
    while True:
        remaining = deadline - time.monotonic()
        require(remaining > 0, "HTTP response timed out")
        sock.settimeout(remaining)
        chunk = sock.recv(16384)
        if not chunk:
            break
        data.extend(chunk)
        require(len(data) <= shared.MAX_REPLY + 16384, "HTTP response exceeds limit")
    head, separator, body = bytes(data).partition(b"\r\n\r\n")
    require(bool(separator), "incomplete HTTP response")
    lines = head.split(b"\r\n")
    require(re.fullmatch(rb"HTTP/1\.[01] %d(?: .*)?" % status, lines[0]) is not None, "unexpected HTTP status")
    headers = {}
    for line in lines[1:]:
        name, sep, value = line.partition(b":")
        name = name.strip().lower()
        require(bool(sep) and name not in headers, "invalid response headers")
        headers[name] = value.strip()
    require(b"transfer-encoding" not in headers and re.fullmatch(rb"[0-9]+", headers.get(b"content-length", b""))
            and int(headers[b"content-length"]) == len(body) and len(body) <= shared.MAX_REPLY,
            "incomplete or duplicate HTTP response")
    try:
        value = json.loads(body)
    except (ValueError, UnicodeDecodeError):
        raise shared.SmokeError("invalid transcription response") from None
    require(isinstance(value, dict), "invalid transcription response")
    return value


def markers(text, expected, forbidden):
    words = set(re.findall(r"[a-z]+", text.lower()))
    require(set(expected) <= words and not set(forbidden) & words, "transcription markers did not match")


def capability(port, key, profile, platform, mode):
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=2)
    try:
        conn.request("GET", "/v1/capabilities", headers={"Authorization": "Bearer " + key, "Connection": "close"})
        reply = conn.getresponse()
        data = reply.read(shared.MAX_REPLY + 1)
        require(reply.status == 200 and len(data) <= shared.MAX_REPLY, "discovery failed")
        value = json.loads(data)
    finally:
        conn.close()
    require(isinstance(value, dict) and value.get("profile_id") == profile
            and (value.get("queue") or {}).get("max_wait_seconds") == 30, "unexpected discovery profile or queue")
    stt = "whisper-large-v3-turbo" if platform == "darwin-arm64" and mode == "transcription" else "parakeet-tdt-0.6b-v3"
    llm = ("Qwen3.5-4B-4bit" if platform == "darwin-arm64" else "Qwen3.5-4B-Q4_K_M") if mode == "full" else None
    require(value.get("components") == {"stt": stt, "llm": llm, "tts": profile if mode == "full" else None},
            "unexpected discovery components")
    state = value.get("state")
    require(state in ("idle", "busy", "unavailable"), "invalid discovery state")
    for operation in ("transcription", "speech", "realtime"):
        item = value.get(operation)
        if mode == "transcription" and operation != "transcription":
            require(item is None, "unexpected offered operation")
        else:
            require(isinstance(item, dict) and item.get("ready") is (state != "unavailable"),
                    "unexpected operation readiness")
    return state


def wait_recovery(port, key, profile, platform, mode, closed):
    # Allow one polling interval and one discovery request beyond the 10s limit.
    unavailable_deadline = closed + 10 + 0.05 + 2
    recovery_deadline = closed + 360
    unavailable = False
    while time.monotonic() < recovery_deadline:
        state = capability(port, key, profile, platform, mode)
        observed = time.monotonic()
        if not unavailable:
            require(observed <= unavailable_deadline, "unavailable state timed out")
            if state == "unavailable":
                unavailable = True
            elif state == "idle":
                raise shared.SmokeError("missed unavailable state before recovery")
        elif state == "idle":
            require(observed <= recovery_deadline, "recovery timed out")
            return
        else:
            require(state != "busy", "busy returned after unavailable")
        time.sleep(0.05)
    raise shared.SmokeError("recovery timed out")


def group_gone(pid):
    try:
        os.killpg(pid, 0)
    except ProcessLookupError:
        return True
    except PermissionError:
        pass
    return False


def check_trace(directory, cli_pid, old, final=False):
    records, boots = trace(directory, cli_pid)
    require(len(boots) <= 2, "unexpected replacement")
    require(boots and boots[0]["generation"] == old, "initial generation changed")
    if len(boots) == 2:
        require(boots[1].get("prior_group_gone") is True, "old worker group survived replacement")
    entries = [(item.get("fixture"), item.get("generation")) for item in records if item["event"] == "enter"]
    wanted = [("A", old)]
    if final:
        require(len(boots) == 2, "wrong generation count")
        wanted.append(("B", boots[-1]["generation"]))
    require(entries == wanted, "unexpected recognition trace")
    require(not any(item["event"] in ("release", "watchdog") for item in records), "held recognition ended")
    return boots


def run_scenario(port, key, cli_pid, directory, wavs, wordsets, profile, platform, mode, scenario):
    require(capability(port, key, profile, platform, mode) == "idle", "service not initially idle")
    for label in ("A", "B"):
        with post(port, key, wavs[label]) as sock:
            markers(response(sock, time.monotonic() + 60), wordsets[label], wordsets["B" if label == "A" else "A"])
    records, boots = trace(directory, cli_pid)
    require(len(boots) == 1 and not any(item["event"] == "enter" for item in records), "invalid preflight trace")
    old = boots[0]["generation"]
    fixture.arm(directory, old)
    sent = time.monotonic()
    sock = post(port, key, wavs["A"])
    try:
        entries, _ = wait_event(directory, cli_pid, "enter", time.monotonic() + 30)
        require(len(entries) == 1 and entries[0].get("fixture") == "A" and entries[0].get("generation") == old,
                "wrong held fixture")
        entered = entries[0]["monotonic_ns"] / 1e9
        # The gateway starts counting just before recognition, so its answer is due after this.
        target = entered + (DEADLINE - 10 if scenario == "connected" else 80)
        while time.monotonic() < target:
            no_reply(sock)
            require(capability(port, key, profile, platform, mode) == "busy", "held request not busy")
            require(len(check_trace(directory, cli_pid, old)) == 1,
                    "worker replaced while client remained connected")
            time.sleep(min(0.1, max(0, target - time.monotonic())))
        no_reply(sock)
        require(capability(port, key, profile, platform, mode) == "busy", "held request not busy")
        no_reply(sock)
        if scenario == "connected":
            timed_out(sock, entered + DEADLINE + 5)
            require(time.monotonic() >= sent + DEADLINE, "answered too early")
        sock.close()
        wait_recovery(port, key, profile, platform, mode, time.monotonic())
        deadline = time.monotonic() + 60
        while capability(port, key, profile, platform, mode) != "idle":
            require(time.monotonic() < deadline, "service did not become idle")
            time.sleep(0.05)
        with post(port, key, wavs["B"]) as fresh:
            markers(response(fresh, time.monotonic() + 60), wordsets["B"], wordsets["A"])
        check_trace(directory, cli_pid, old, final=True)
        return old
    finally:
        sock.close()


def cleanup_groups(directory, cli_pid):
    _, boots = trace(directory, cli_pid)
    deadline = time.monotonic() + 20
    while time.monotonic() < deadline and any(not group_gone(item["pid"]) for item in boots):
        time.sleep(0.05)
    remaining = [item["pid"] for item in boots if not group_gone(item["pid"])]
    for pid in remaining:
        try:
            os.killpg(pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
    forced_deadline = time.monotonic() + 5
    while time.monotonic() < forced_deadline and any(not group_gone(pid) for pid in remaining):
        time.sleep(0.05)
    require(not remaining, "worker groups required forced cleanup")


def main():
    parser = argparse.ArgumentParser(description="Manual packaged transcription deadline check")
    parser.add_argument("--scenario", required=True, choices=("connected", "disconnect"))
    parser.add_argument("--service", required=True, choices=("transcription", "full"))
    parser.add_argument("--archive", required=True, type=Path)
    parser.add_argument("--runner", required=True, type=Path)
    parser.add_argument("--seed", required=True, type=Path)
    parser.add_argument("--version", required=True)
    parser.add_argument("--source", required=True)
    parser.add_argument("--manifest-sha256", required=True, nargs=2)
    parser.add_argument("--wav-a", required=True, type=Path)
    parser.add_argument("--wav-b", required=True, type=Path)
    parser.add_argument("--markers-a", required=True, nargs="+")
    parser.add_argument("--markers-b", required=True, nargs="+")
    args = parser.parse_args()
    require(re.fullmatch(r"[0-9a-f]{40}", args.source) is not None, "invalid source commit")
    words = {"A": args.markers_a, "B": args.markers_b}
    require(all(re.fullmatch(r"[a-z]+", word) for group in words.values() for word in group)
            and not set(words["A"]) & set(words["B"]), "markers must be disjoint lowercase words")
    data_a, fingerprint_a = fixture_wav(args.wav_a)
    data_b, fingerprint_b = fixture_wav(args.wav_b)
    require(fingerprint_a != fingerprint_b, "fixtures are identical")
    platform = speech.candidate_platform()
    started = time.monotonic()
    print(f"scenario={args.scenario} platform={platform} service={args.service} "
          f"version={args.version} source={args.source}", flush=True)
    with tempfile.TemporaryDirectory(prefix="boubou-deadline-") as temporary:
        workspace = Path(temporary).resolve()
        candidate, cache, profile = stage(args.archive.resolve(), args.runner.resolve(), args.seed.resolve(),
                                          workspace, platform=platform, version=args.version,
                                          source=args.source, manifest_digests=args.manifest_sha256,
                                          mode=args.service)
        voice = candidate / "qwen" / "voice.py"
        fixture.install(workspace, voice, native.sha256(voice), {"A": fingerprint_a, "B": fingerprint_b})
        env = {"PATH": "", "HOME": str(workspace / "home"), "TMPDIR": str(workspace / "tmp"),
               "BOUBOU_VOICES_DIR": str(workspace / "voices"), "HF_HUB_OFFLINE": "1",
               "TRANSFORMERS_OFFLINE": "1"}
        directory = workspace / "evidence"
        pids = []
        old = None
        try:
            with shared.service(candidate / "boubou", cache, True, profile=profile,
                                api=None if args.service == "full" else "transcription",
                                env=env, cwd=workspace / "work", include_pid=True,
                                on_spawn=pids.append) as (port, key, cli_pid):
                old = run_scenario(port, key, cli_pid, directory, {"A": data_a, "B": data_b}, words,
                                   profile, platform, args.service, args.scenario)
        finally:
            if pids:
                cleanup_groups(directory, pids[0])
        check_trace(directory, pids[0], old, final=True)
    print(f"status=passed elapsed_seconds={time.monotonic() - started:.1f} markers=true generations=2", flush=True)


if __name__ == "__main__":
    try:
        main()
    except Exception:
        print("deadline check failed; local inputs or observed behavior did not satisfy the assay",
              file=sys.stderr)
        sys.exit(1)
