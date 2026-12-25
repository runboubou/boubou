"""Start one private Windows T1 service from the owner's inherited pipe."""

import os
import platform
import re
import socket
import struct
import sys
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from threading import Event

if sys.platform == "win32":
    import _winapi


HANDOFF = struct.Struct("<4sQBH64s32s628s")
HANDOFF_TIMEOUT = 10


def _receive(handle):
    deadline = time.monotonic() + HANDOFF_TIMEOUT
    data = bytearray()
    while True:
        if time.monotonic() >= deadline:
            raise TimeoutError
        if len(data) == HANDOFF.size:
            break
        # This process is the only reader. Never block waiting for the rest
        # of a record if the owner stalls after a short write.
        available = _winapi.PeekNamedPipe(handle)[0]
        if available > HANDOFF.size - len(data):
            raise ValueError
        if not available:
            time.sleep(0.01)
            continue
        chunk, error = _winapi.ReadFile(handle, available)
        if error or not chunk:
            raise ValueError
        data.extend(chunk)
    version, luid, node, port, key, link, share = HANDOFF.unpack(data)
    realtime = version == b"BBR1" and luid != 0 and node < 32
    selected = version in (b"BBS1", b"BBT1", b"BBC1") and luid == 0 and node == 0 and link == bytes(32)
    if (not (realtime or selected) or not port
            or not re.fullmatch(b"[0-9a-f]{64}", key)
            or link != bytes(32) and not re.fullmatch(b"[0-9a-f]{32}", link)):
        raise ValueError
    return version, luid, node, port, key, None if link == bytes(32) else link.decode("ascii"), share


def _owner_open(handle):
    try:
        if _winapi.PeekNamedPipe(handle)[0]:
            raise ValueError  # There is no second message.
    except OSError as error:
        if error.winerror == _winapi.ERROR_BROKEN_PIPE:
            return False
        raise
    return True


def check_reservation(sock: socket.socket, service="Realtime"):
    """Require a private, bound IPv4 loopback TCP socket that has not started listening."""
    try:
        sock.set_inheritable(False)
        host, port = sock.getsockname()
        # A socket wrapped around an existing handle can have a caller-supplied type.
        if (sock.family != socket.AF_INET or sock.type != socket.SOCK_STREAM
                or sock.getsockopt(socket.SOL_SOCKET, socket.SO_TYPE) != socket.SOCK_STREAM
                or sock.proto not in (0, socket.IPPROTO_TCP) or host != "127.0.0.1" or not port
                or sock.getsockopt(socket.SOL_SOCKET, socket.SO_ACCEPTCONN)):
            raise ValueError
        try:
            sock.getpeername()
        except OSError:
            pass
        else:
            raise ValueError
    except (OSError, ValueError):
        raise ValueError(f"Invalid Windows {service} socket") from None


def _run(handle):
    version, luid, node, port, key, link, share = _receive(handle)
    with socket.fromshare(share) as sock:
        sock.set_inheritable(False)
        if sock.getsockname()[1] != port or not sock.getsockopt(socket.SOL_SOCKET, socket.SO_EXCLUSIVEADDRUSE):
            raise ValueError

        # CPython 3.11's win32_ver() otherwise runs cmd /c ver on speech
        # imports. Use its sys.getwindowsversion().platform_version fallback.
        platform._syscmd_ver = lambda system="": (system, "", "")
        speech_only = version in (b"BBS1", b"BBT1", b"BBC1")
        if speech_only:
            check_reservation(sock, "speech")
        else:
            import boubou_realtime

        if not _owner_open(handle):
            # Report a bad reservation even when the owner stopped before serve().
            if not speech_only:
                boubou_realtime.check_reservation(sock)
            return
        stop, finished = Event(), Event()

        def watch():
            try:
                while not finished.wait(0.05) and _owner_open(handle):
                    pass
            finally:
                stop.set()

        root = Path(sys.executable).parent.parent
        with ThreadPoolExecutor(1) as pool:
            monitor = pool.submit(watch)
            try:
                if speech_only:
                    import boubou_speech

                    if version == b"BBS1":
                        boubou_speech.serve_speech(sock, stop, root / "tts", key)
                    elif version == b"BBT1":
                        boubou_speech.serve_transcription(sock, stop, root / "stt", key)
                    else:
                        boubou_speech.serve_speech_transcription(sock, stop, root / "tts", root / "stt", key)
                else:
                    boubou_realtime.serve(
                        sock, stop, server_dir=root / "llm", model_dir=root / "model",
                        parakeet_dir=root / "stt", pocket_dir=root / "tts", vad_dir=root / "vad",
                        luid=luid, node=node, runner_key=key, link_key=link,
                    )
            finally:
                finished.set()
            monitor.result()


def main():
    if len(sys.argv) != 2 or not re.fullmatch("[1-9][0-9]{0,19}", sys.argv[1]):
        raise ValueError
    handle = int(sys.argv[1])
    if handle >= 2**64:
        raise ValueError
    try:
        os.set_handle_inheritable(handle, False)
        if _winapi.GetFileType(handle) != 3:  # FILE_TYPE_PIPE
            raise ValueError
        if any(stream is not None for stream in (sys.stdin, sys.stdout, sys.stderr)):
            raise ValueError
        _run(handle)
    finally:
        _winapi.CloseHandle(handle)


if __name__ == "__main__":
    try:
        main()
    except BaseException as error:
        # The host needs only the exit status. Errors may contain paths or credentials.
        raise SystemExit(getattr(error, "exit_status", 1)) from None
