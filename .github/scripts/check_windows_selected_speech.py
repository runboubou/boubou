#!/usr/bin/env python3
"""Exercise the installed Windows speech-only CLI with real Pocket CPU audio."""

import argparse
import ctypes
import hashlib
import http.client
import io
import json
import os
import queue
import re
import shutil
import signal
import socket
import stat
import struct
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import wave
from contextlib import contextmanager
from pathlib import Path, PurePosixPath

SOURCE = Path(__file__).resolve().parents[2] / "packaging" / "qwen" / "windows"
sys.path.insert(0, str(SOURCE))
import build_archive
import parakeet
import pocket

MAX_AUDIO = 12 * 1024 * 1024


class FixtureError(RuntimeError):
    """A fixed check message authored by this fixture."""


class ServiceExited(FixtureError):
    def __init__(self, returncode):
        super().__init__("service exited before readiness")
        self.returncode = returncode


class StageFailure(Exception):
    def __init__(self, label, error):
        self.label = label
        self.error = error


@contextmanager
def stage(label):
    print(f"Stage: {label}", flush=True)
    try:
        yield
    except StageFailure:
        raise
    except Exception as error:
        raise StageFailure(label, error) from None


def diagnostic(error):
    label = error.label if isinstance(error, StageFailure) else "setup"
    error = error.error if isinstance(error, StageFailure) else error
    name = type(error).__name__
    if not re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]{0,79}", name):
        name = "Exception"
    detail = str(error) if isinstance(error, FixtureError) else name
    for field in ("winerror", "errno", "returncode"):
        value = getattr(error, field, None)
        if type(value) is int:
            detail += f" {field}={value}"
    return f"Windows selected-speech acceptance failed at {label}: {detail}"


def require(condition, message):
    if not condition:
        raise FixtureError(message)


@contextmanager
def task_directory():
    temporary = tempfile.TemporaryDirectory(prefix="boubou-selected-")
    try:
        yield Path(temporary.name)
    finally:
        failed = sys.exc_info()[0] is not None
        try:
            temporary.cleanup()
        except Exception:
            if not failed:
                raise


def copy_tree(source, target):
    # Never follow a junction, symlink or another reparse point out of the input.
    for root, dirs, files in os.walk(source, followlinks=False):
        for path in [Path(root), *(Path(root) / name for name in dirs + files)]:
            info = path.lstat()
            require(not stat.S_ISLNK(info.st_mode) and not getattr(info, "st_file_attributes", 0) & 0x400,
                    "input contains a reparse point")
    shutil.copytree(source, target, symlinks=True)


def inventory(directory):
    require({p.name for p in directory.iterdir()} == set(pocket.FILES), "unexpected Pocket files")
    result = {}
    for name, (_, _, size, digest) in pocket.FILES.items():
        path = directory / name
        info = path.lstat()
        require(stat.S_ISREG(info.st_mode) and not getattr(info, "st_file_attributes", 0) & 0x400,
                "Pocket input is not a regular file")
        with path.open("rb") as stream:
            actual = hashlib.file_digest(stream, "sha256").hexdigest()
        require(info.st_size == size and actual == digest, "Pocket file does not match pin")
        result[name] = (info.st_size, info.st_mtime_ns, actual)
    return result


def unpack(pair, root, *, profile="speech"):
    require(profile in ("speech", "transcription", "speech-transcription"), "unexpected index profile")
    index_bytes = (pair / "index.json").read_bytes()
    index = json.loads(index_bytes)
    require(index["version"] == 1 and index["profile"] == profile, "unexpected index profile")
    entries = index["entries"]
    names = [entry["path"] for entry in entries]
    components = {"speech": {"py", "tts"}, "transcription": {"py", "stt"},
                  "speech-transcription": {"py", "tts", "stt"}}[profile]
    require(len(names) == len(set(names)) and {n.split("/", 1)[0] for n in names} == components,
            "unexpected index components")
    if "tts" in components:
        require("py/pythonw.exe" in names and {n for n in names if n.startswith("tts/")} ==
                {"tts/" + name for name in pocket.FILES}, "unexpected speech index")
    if "stt" in components:
        require("py/pythonw.exe" in names and {n for n in names if n.startswith("stt/")} ==
                {"stt/manifest.json", "stt/model.safetensors", "stt/tokenizer.model"},
                "unexpected transcription index")
    for entry in entries:
        parts = entry["path"].split("/")
        require(len(parts) >= 2 and all(part not in ("", ".", "..") and
                re.fullmatch(r"[a-zA-Z0-9_+.() -]+", part) for part in parts), "unsafe index path")
        if entry["path"].startswith("tts/"):
            _, _, size, digest = pocket.FILES[parts[-1]]
            require(entry["size"] == size and entry["sha256"] == digest, "wrong Pocket index pin")
        elif entry["path"].startswith("stt/") and parts[-1] in parakeet.SHA256:
            require(entry["sha256"] == parakeet.SHA256[parts[-1]], "wrong Parakeet index pin")
    archive_path = pair / "runner.tar.gz"
    with archive_path.open("rb") as stream:
        digest = hashlib.file_digest(stream, "sha256").hexdigest()
    require(archive_path.stat().st_size == index["size"] and digest == index["sha256"], "archive mismatch")
    expected = {entry["path"]: entry for entry in entries}
    root.mkdir()
    seen = set()
    with tarfile.open(archive_path, "r:gz") as archive:
        for member in archive:
            name = member.name
            require(name in expected and name not in seen and member.isfile(), "unexpected archive member")
            entry = expected[name]
            require(member.size == entry["size"], "archive member size mismatch")
            destination = root.joinpath(*PurePosixPath(name).parts)
            destination.parent.mkdir(parents=True, exist_ok=True)
            with archive.extractfile(member) as source, destination.open("xb") as output:
                digest = hashlib.sha256()
                while chunk := source.read(1024 * 1024):
                    digest.update(chunk)
                    output.write(chunk)
            require(digest.hexdigest() == entry["sha256"], "archive member digest mismatch")
            seen.add(name)
    require(seen == set(expected), "missing archive member")
    return hashlib.sha256(index_bytes).hexdigest()


def response(port, method, path, *, key=None, body=None, content_type="application/json"):
    headers = {"Connection": "close"}
    if key is not None:
        headers["Authorization"] = "Bearer " + key
    if body is not None:
        headers["Content-Type"] = content_type
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=180)
    try:
        conn.request(method, path, body=body, headers=headers)
        result = conn.getresponse()
        data = result.read(MAX_AUDIO + 1)
        require(len(data) <= MAX_AUDIO, "response too large")
        return result.status, result.getheader("Content-Type", "").split(";", 1)[0].lower(), data
    finally:
        conn.close()


def json_response(port, method, path, expected, key=None):
    status, _, data = response(port, method, path, key=key)
    require(status == expected, "unexpected API status")
    return json.loads(data)


def exercise(port, key, *, stream):
    phase = "offline" if stream else "cold"
    with stage(f"{phase} authenticated capabilities"):
        json_response(port, "GET", "/v1/capabilities", 401)
        cap = json_response(port, "GET", "/v1/capabilities", 200, key)
        require(cap["components"] == {"stt": None, "llm": None, "tts": "pocket-tts:english_2026-10"}
                and cap["speech"]["ready"] and cap["speech"]["default_voice"] == "alba"
                and cap["transcription"] is None and cap["realtime"] is None, "unexpected capabilities")
        voices = json_response(port, "GET", "/v1/audio/voices", 200, key)
        require(voices["voices"] == [{"id": "alba", "name": "Alba", "languages": [{"code": "en", "title": "English"}]}], "unexpected voices")
        error = json_response(port, "POST", "/v1/audio/transcriptions", 400, key)
        require(error["error"]["code"] == "unsupported_profile", "transcription not disabled")
        for path in ("/", "/docs", "/openapi.json"):
            json_response(port, "GET", path, 404, key)
    with stage(f"{phase} authenticated synthesis"):
        payload = json.dumps({"input": "Hello, dinner is ready.", "voice": "alba",
                              "response_format": "pcm" if stream else "wav", "stream": stream}).encode()
        status, kind, audio = response(port, "POST", "/v1/audio/speech", key=key, body=payload)
        require(status == 200 and kind == ("audio/pcm" if stream else "audio/wav"), "speech request failed")
        if stream:
            frames = audio
        else:
            with wave.open(io.BytesIO(audio), "rb") as wav:
                require(wav.getnchannels() == 1 and wav.getsampwidth() == 2 and wav.getframerate() == 24000
                        and wav.getcomptype() == "NONE" and wav.getnframes() > 0, "unexpected WAV format")
                frames = wav.readframes(wav.getnframes())
        require(frames and len(frames) % 2 == 0 and any(abs(value[0]) > 32 for value in struct.iter_unpack("<h", frames)),
                "speech audio is empty or silent")
        return None if stream else audio


class AclCheckFailed(FixtureError):
    def __init__(self, message, winerror=None):
        super().__init__(message)
        self.winerror = winerror


class AclSizeInformation(ctypes.Structure):
    _fields_ = [("ace_count", ctypes.c_uint32), ("bytes_in_use", ctypes.c_uint32),
                ("bytes_free", ctypes.c_uint32)]


class AllowedAce(ctypes.Structure):
    _fields_ = [("ace_type", ctypes.c_uint8), ("flags", ctypes.c_uint8),
                ("size", ctypes.c_uint16), ("mask", ctypes.c_uint32),
                ("sid_start", ctypes.c_uint32)]


class TokenUser(ctypes.Structure):
    _fields_ = [("sid", ctypes.c_void_p), ("attributes", ctypes.c_uint32)]


def check_ace_policy(ace_type, flags, size, mask):
    require(ace_type == 0 and flags == 0 and size >= 16,
            "API key ACE is not an explicit non-inheriting Allow")
    require(mask == 0x001f01ff, "API key ACE has the wrong access mask")


def check_acl(path):
    advapi = ctypes.WinDLL("advapi32", use_last_error=True)
    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    pointer = ctypes.c_void_p
    dword = ctypes.c_uint32

    def bind(library, name, args, result):
        function = getattr(library, name)
        function.argtypes, function.restype = args, result
        return function

    named = bind(advapi, "GetNamedSecurityInfoW",
                 [ctypes.c_wchar_p, dword, dword, ctypes.POINTER(pointer), ctypes.POINTER(pointer),
                  ctypes.POINTER(pointer), ctypes.POINTER(pointer), ctypes.POINTER(pointer)], dword)
    control_info = bind(advapi, "GetSecurityDescriptorControl",
                        [pointer, ctypes.POINTER(ctypes.c_uint16), ctypes.POINTER(dword)], ctypes.c_int)
    acl_info = bind(advapi, "GetAclInformation", [pointer, pointer, dword, dword], ctypes.c_int)
    get_ace = bind(advapi, "GetAce", [pointer, dword, ctypes.POINTER(pointer)], ctypes.c_int)
    equal_sid = bind(advapi, "EqualSid", [pointer, pointer], ctypes.c_int)
    open_token = bind(advapi, "OpenProcessToken", [pointer, dword, ctypes.POINTER(pointer)], ctypes.c_int)
    token_info = bind(advapi, "GetTokenInformation",
                      [pointer, dword, pointer, dword, ctypes.POINTER(dword)], ctypes.c_int)
    current_process = bind(kernel, "GetCurrentProcess", [], pointer)
    close_handle = bind(kernel, "CloseHandle", [pointer], ctypes.c_int)
    local_free = bind(kernel, "LocalFree", [pointer], pointer)

    def checked(value, message):
        if not value:
            raise AclCheckFailed(message, ctypes.get_last_error())

    descriptor, dacl, token = pointer(), pointer(), pointer()
    try:
        # SE_FILE_OBJECT, DACL_SECURITY_INFORMATION; Windows owns the returned descriptor.
        status = named(str(path), 1, 4, None, None, ctypes.byref(dacl), None, ctypes.byref(descriptor))
        if status:
            raise AclCheckFailed("API key ACL query failed", status)
        require(descriptor.value is not None, "API key security descriptor is missing")
        control, revision = ctypes.c_uint16(), dword()
        checked(control_info(descriptor, ctypes.byref(control), ctypes.byref(revision)),
                "API key DACL control query failed")
        require(control.value & 0x1000, "API key DACL is not protected")
        require(dacl.value is not None, "API key DACL is missing")
        info = AclSizeInformation()
        checked(acl_info(dacl, ctypes.byref(info), ctypes.sizeof(info), 2), "API key ACL information query failed")
        require(info.ace_count == 1, "API key DACL has the wrong ACE count")
        ace_pointer = pointer()
        checked(get_ace(dacl, 0, ctypes.byref(ace_pointer)), "API key ACE query failed")
        require(ace_pointer.value is not None, "API key ACE is missing")
        ace = ctypes.cast(ace_pointer, ctypes.POINTER(AllowedAce)).contents
        check_ace_policy(ace.ace_type, ace.flags, ace.size, ace.mask)

        checked(open_token(current_process(), 8, ctypes.byref(token)), "API token open failed")
        size = dword()
        first = token_info(token, 1, None, 0, ctypes.byref(size))
        error = ctypes.get_last_error()
        if first or error != 122:
            raise AclCheckFailed("API token size query failed", error)
        require(ctypes.sizeof(TokenUser) <= size.value <= 65536, "API token size is invalid")
        words = (size.value + ctypes.sizeof(ctypes.c_size_t) - 1) // ctypes.sizeof(ctypes.c_size_t)
        buffer = (ctypes.c_size_t * words)()
        checked(token_info(token, 1, ctypes.byref(buffer), size.value, ctypes.byref(size)),
                "API token query failed")
        user = ctypes.cast(buffer, ctypes.POINTER(TokenUser)).contents
        require(user.sid is not None, "API token SID is missing")
        sid = pointer(ace_pointer.value + AllowedAce.sid_start.offset)
        require(equal_sid(sid, user.sid), "API key ACE has the wrong SID")
    finally:
        if token.value:
            close_handle(token)
        if descriptor.value:
            local_free(descriptor)


def wait_ready(process, lines, temp):
    deadline = time.monotonic() + 360
    address = path = None
    while time.monotonic() < deadline:
        status = process.poll()
        if status is not None:
            raise ServiceExited(status)
        try:
            line = lines.get(timeout=min(1, max(0.01, deadline - time.monotonic())))
        except queue.Empty:
            continue
        if match := re.fullmatch(r"Ready: http://127\.0\.0\.1:([1-9][0-9]{0,4})", line):
            require(address is None, "duplicate ready address")
            address = int(match.group(1))
            require(address <= 65535, "invalid ready port")
        elif line.startswith("API key file: "):
            require(path is None, "duplicate key path")
            path = Path(line.removeprefix("API key file: "))
            require(path.is_absolute() and path.name == "api-key" and path.parent.parent == temp,
                    "unexpected key path")
        else:
            raise FixtureError("unexpected service readiness output")
        if address and path:
            return address, path
    raise FixtureError("service readiness timed out")


def allocated_console():
    kernel = ctypes.windll.kernel32
    processes = (ctypes.c_ulong * 1)()
    if kernel.GetConsoleProcessList(processes, 1):
        return False
    require(kernel.AllocConsole() != 0, "cannot allocate test console")
    return True


def run_service(exe, root, index, pin, temp, *, offline, apis="speech", callback=exercise):
    phase = "offline" if offline else "cold"
    args = [str(exe), "serve", "pocket-tts:english_2026-10", "--apis", apis, "--headless",
            "--local", "--require-key", "--runner", str(root), "--index", str(index), "--index-sha256", pin]
    if offline:
        args.append("--offline")
    env = dict(os.environ, TEMP=str(temp), TMP=str(temp), CUDA_VISIBLE_DEVICES="-1")
    with stage(f"{phase} launch"):
        process = subprocess.Popen(args, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                                   text=True, encoding="utf-8", env=env,
                                   creationflags=subprocess.CREATE_NEW_PROCESS_GROUP)
    lines = queue.Queue()
    reader = threading.Thread(target=lambda: [lines.put(line.rstrip("\r\n")) for line in process.stdout], daemon=True)
    graceful = False
    try:
        with stage(f"{phase} readiness"):
            reader.start()
            port, key_path = wait_ready(process, lines, temp)
        with stage(f"{phase} key DACL"):
            check_acl(key_path)
            data = key_path.read_bytes()
            require(re.fullmatch(rb"[0-9a-f]{64}\n", data) is not None, "invalid API key file")
        result = callback(port, data[:-1].decode("ascii"), stream=offline)
        with stage(f"{phase} Ctrl+Break"):
            process.send_signal(signal.CTRL_BREAK_EVENT)
            require(process.wait(timeout=30) == 0, "service did not stop cleanly")
            graceful = True
        with stage(f"{phase} key and work cleanup"):
            require(not key_path.exists() and not key_path.parent.exists(), "worker files survived shutdown")
        with stage(f"{phase} listener cleanup"):
            with socket.socket() as probe:
                probe.settimeout(5)
                require(probe.connect_ex(("127.0.0.1", port)) == 10061, "listener survived shutdown")
    finally:
        failed = sys.exc_info()[0] is not None
        try:
            if process.poll() is None:
                process.kill()
                process.wait(timeout=15)
            if reader.ident is not None:
                reader.join(timeout=5)
            require(not reader.is_alive(), "service output reader did not stop")
            process.stdout.close()
        except Exception:
            if not failed:
                raise
    require(graceful, "service shutdown was not verified")
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("python", type=Path)
    parser.add_argument("pocket", type=Path)
    parser.add_argument("--save-wav", type=Path, help="New file for the synthetic cold WAV")
    args = parser.parse_args()
    require(sys.platform == "win32", "Windows is required")
    require(all(p.is_absolute() for p in (args.exe, args.python, args.pocket)), "absolute inputs required")
    require(args.exe.is_file() and args.python.is_dir() and args.pocket.is_dir(), "missing input")
    drive = Path(tempfile.gettempdir()).anchor
    get_drive_type = ctypes.windll.kernel32.GetDriveTypeW
    get_drive_type.argtypes = [ctypes.c_wchar_p]
    get_drive_type.restype = ctypes.c_uint
    require(drive and get_drive_type(drive) == 3, "a local fixed temporary volume is required")
    with stage("console"):
        allocated = allocated_console()
    try:
        with task_directory() as work:
            with stage("stage inputs"):
                staged = work / "stage"
                staged.mkdir()
                copy_tree(args.python, staged / "py")
                copy_tree(args.pocket, staged / "tts")
                inventory(staged / "tts")
            with stage("archive"):
                pair = work / "pair"
                build_archive.write_archive(staged, pair, profile="speech")
            with stage("unpack"):
                root = work / "Moved 语音"
                pin = unpack(pair, root)
                before = inventory(root / "tts")
                temp = work / "temp"
                temp.mkdir()
            command = [str(args.exe), "serve", "pocket-tts:english_2026-10", "--apis", "speech", "--headless",
                       "--local", "--require-key", "--runner", str(root), "--index", str(pair / "index.json"),
                       "--index-sha256", "0" * 64]
            missing_key = [arg for arg in command if arg != "--require-key"]
            wrong_model = command.copy()
            wrong_model[2] = "unsupported-model"
            for label, invalid in (("CLI missing key", missing_key), ("CLI wrong model", wrong_model)):
                with stage(label):
                    result = subprocess.run(invalid, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                            stderr=subprocess.DEVNULL, timeout=60,
                                            creationflags=subprocess.CREATE_NEW_PROCESS_GROUP)
                    require(result.returncode == 2 and b"Ready:" not in result.stdout,
                            "invalid CLI selection was accepted")
            with stage("CLI bad index pin"):
                bad = subprocess.run(command, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                                     timeout=60, creationflags=subprocess.CREATE_NEW_PROCESS_GROUP)
                require(bad.returncode != 0 and b"Ready:" not in bad.stdout, "invalid index was accepted")
            for offline in (False, True):
                audio = run_service(args.exe, root, pair / "index.json", pin, temp, offline=offline)
                if not offline and args.save_wav is not None:
                    with stage("save synthetic WAV"):
                        with args.save_wav.open("xb") as output:
                            output.write(audio)
                with stage("offline inventory" if offline else "cold inventory"):
                    require(inventory(root / "tts") == before, "Pocket inventory changed")
                print("offline PCM and cleanup passed" if offline else "WAV and cleanup passed", flush=True)
    finally:
        failed = sys.exc_info()[0] is not None
        try:
            if allocated:
                ctypes.windll.kernel32.FreeConsole()
        except Exception:
            if not failed:
                raise


if __name__ == "__main__":
    try:
        main()
    except Exception as error:
        print(diagnostic(error), file=sys.stderr)
        sys.exit(1)
