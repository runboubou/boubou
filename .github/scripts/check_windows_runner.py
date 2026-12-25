"""Exercise the Rust job owner and the real boubou_runner without models."""

import _winapi
import base64
import ctypes
import hashlib
import json
import os
import shutil
import socket
import struct
import subprocess
import sys
import time
import zipfile
from contextlib import contextmanager
from pathlib import Path
from tempfile import TemporaryDirectory

SESSION_CASES = (
    "session-typed",
    "session-interrupt",
    "session-held",
    "session-busy", "session-replaced",
    "session-link",
    "session-assistance",
    "session-delayed",
    "session-refused", "session-after-refused",
    "session-withheld", "session-after-withheld",
    "session-wrong-audio", "session-after-wrong-audio",
    "session-cancelled", "session-after-cancelled",
    "session-crash", "session-after-crash",
    "session-model", "session-after-model",
    "session-recording",
    "session-recording-revoked", "session-after-recording-revoked",
)
CASES = ("clean", "plain", "failure", "model", "crash", "cancel", "stuck", "loading", "closing", *SESSION_CASES, "host")
NO_LAUNCH = ("selection-unverified", "selection-stale", "selection-cancelled")
PRIVATE = "private-fixture"
LOOPBACK = "127.0.0.1"


def wait(path, host=None):
    deadline = time.monotonic() + 30
    while not path.exists():
        if host is not None and host.poll() is not None:
            raise AssertionError(f"Host exited before {path.parent.name}/{path.name}")
        if time.monotonic() >= deadline:
            raise TimeoutError(f"Missing {path.parent.name}/{path.name}")
        time.sleep(0.01)


def scenario():
    work = Path(sys.executable).parents[2]
    return work / (work / "case").read_text()


def descendant():
    # Keep a second listener alive independently of both the pipe and the runner.
    with socket.socket() as sock:
        sock.setsockopt(socket.SOL_SOCKET, socket.SO_EXCLUSIVEADDRUSE, 1)
        sock.bind((LOOPBACK, 0))
        sock.listen()
        case = scenario()
        (case / "child").write_text(f"{os.getpid()} {sock.getsockname()[1]}")
        (case / "listening").touch()
        time.sleep(120)


def websocket_fixture(sock, stop, case, key, link):
    import asyncio
    from http import HTTPStatus

    from websockets.exceptions import ConnectionClosed
    from websockets.asyncio.server import ServerConnection, serve

    name = case.name
    session_id = "fixture-session"

    def count(marker):
        with (case / marker).open("ab") as stream:
            stream.write(b"x")

    class CountedConnection(ServerConnection):
        def __init__(self, *args, **kwargs):
            count("accepts")
            super().__init__(*args, **kwargs)

    def handshake(connection, request):
        if request.path != "/v1/realtime" or request.headers.get_all("Boubou-Runner-Key") != [key]:
            (case / "bad-request").touch()
        if any(link in value for _, value in request.headers.raw_items()):
            (case / "bad-request").touch()
        if name == "session-refused" or (case / "bad-request").exists():
            response = connection.respond(HTTPStatus.FORBIDDEN, f"{PRIVATE} {key} {link}")
            response.headers["Fixture-Private"] = f"{PRIVATE} {key}"
            return response
        return None

    async def exchange(connection):
        async def send(kind, **fields):
            await connection.send(json.dumps(dict(type=kind, **fields)))

        async def receive():
            return json.loads(await asyncio.wait_for(connection.recv(), 8))

        async def expect_disconnect():
            try:
                await receive()
            except ConnectionClosed:
                return
            raise AssertionError("Unexpected additional request")

        async def append(samples):
            event = await receive()
            assert set(event) == {"type", "audio"}
            assert event["type"] == "input_audio_buffer.append"
            assert base64.b64decode(event["audio"], validate=True) == struct.pack(
                f"<{len(samples)}h", *samples
            )

        # Connection numbers start at 1. The host never opens two at once.
        number = (case / "accepts").stat().st_size
        if name == "session-busy" and number > 1 or name == "session-replaced" and number == 2:
            await send("error", error={"type": "session_limit_reached", "message": PRIVATE})
            return
        try:
            await send("session.created", event_id="fixture-created", session={
                "id": session_id, "type": "realtime", "audio": {"input": {"format": None}},
            })
            update = await receive()
            assert update["type"] == "session.update"
            audio = update["session"]["audio"]
            assert audio["output"]["format"] == {"type": "audio/pcm", "rate": 24000}
            assert audio["input"] == {"turn_detection": {
                "type": "server_vad", "interrupt_response": True, "silence_duration_ms": 30000,
            }}
            (case / "update").touch()
            if name in ("session-withheld", "session-cancelled"):
                await expect_disconnect()
                return
            if name == "session-wrong-audio":
                audio["output"]["format"]["rate"] = 16000
            await send("session.updated", event_id="fixture-updated",
                 session={"id": session_id, "type": "realtime", "audio": audio, "instructions": PRIVATE})
            if name == "session-wrong-audio":
                await expect_disconnect()
                return
            if name in ("session-busy", "session-replaced", "session-link") and number == 1:
                await expect_disconnect()
                return
            if name == "session-recording-revoked":
                await send("error", error={"message": f"{PRIVATE} {key} {link}"})
                await append([23] * 8000)
                (case / "audio-prefix").touch()
                await expect_disconnect()
                return
            async def answer(metadata=None, call=None):
                reply = {"id": "fixture-answer", **({"metadata": metadata} if metadata else {})}
                await send("response.created", response=dict(reply, status="in_progress"))
                part = dict(response_id="fixture-answer", item_id="fixture-message",
                            output_index=0, content_index=0)
                await send("response.output_audio_transcript.delta", delta="One", **part)
                # Deltas that end inside a 2,400-sample speaker write and on an odd count.
                for pcm in ([-32768, -1, 0, 1, 32767], [7] * 4800, [-7] * 2401):
                    audio = base64.b64encode(struct.pack(f"<{len(pcm)}h", *pcm)).decode()
                    await send("response.output_audio.delta", delta=audio, **part)
                await send("response.output_audio_transcript.delta", delta=", two.", **part)
                if call:
                    await send("response.function_call_arguments.done", response_id="fixture-answer",
                               call_id="fixture-call", name=call, arguments="{}")
                await send("response.done", response=dict(reply, status="completed"))

            async def settle(kind):
                """Confirm one write of the game link."""
                event = await receive()
                assert event["type"] == kind
                if kind == "session.update":
                    await send("session.updated", session=dict(event["session"], id=session_id))
                    return event["session"]
                await send("conversation.item.created", item=event["item"])
                return event["item"]

            async def line(metadata, pcm=()):
                """A reply without text."""
                reply = {"id": "fixture-line", "metadata": metadata}
                await send("response.created", response=dict(reply, status="in_progress"))
                if pcm:
                    await send("response.output_audio.delta", response_id="fixture-line",
                               item_id="fixture-message", output_index=0, content_index=0,
                               delta=base64.b64encode(struct.pack(f"<{len(pcm)}h", *pcm)).decode())
                await send("response.done", response=dict(reply, status="completed"))

            if name == "session-link" and number < 4:
                settings = await settle("session.update")
                assert settings["instructions"] == "Speak briefly." and settings["tools"] == []
                if number == 3:
                    # This launch has no decision package, so the runner refuses to enable one.
                    event = await receive()
                    assert event["session"]["decision_model"] == "enabled"
                    await send("error", error={"type": "invalid_request_error",
                                               "event_id": event["event_id"], "message": PRIVATE})
                    await expect_disconnect()
                    return
                for text in ('[context, not said by the user] {"near":true}', "Count to two."):
                    item = await settle("conversation.item.create")
                    assert item["content"] == [{"type": "input_text", "text": text}]
                tools = (await settle("session.update"))["tools"]
                assert [tool["name"] for tool in tools] == ["wait"]
                request = await receive()
                assert request["type"] == "response.create"
                await answer(request["response"]["metadata"], call="wait")
                output = await settle("conversation.item.create")
                assert (output["call_id"], output["output"]) == ("fixture-call", "refused: Too far.")
                # The correction comes back empty. The host then has the game's own line
                # read, which needs the link key of this launch.
                request = await receive()
                assert request["response"]["metadata"]["boubou_correction"] == "1"
                await line(request["response"]["metadata"])
                speak = await receive()
                assert speak == {"type": "boubou.link.speak", "event_id": speak["event_id"],
                                 "text": "What?", "key": link}
                await line({"boubou_request": speak["event_id"]}, [3] * 10)
                # Each press sends the game's state and marks its hold. The tap sends no
                # audio, and the audio of the take follows its mark.
                for _ in range(2):
                    item = await settle("conversation.item.create")
                    assert item["content"] == [{
                        "type": "input_text", "text": "[context, not said by the user] {}"}]
                    hold = await receive()
                    assert hold == {"type": "boubou.link.hold",
                                    "event_id": hold["event_id"], "key": link}
                await append([i % 200 + 1 for i in range(8000)])
                assert await receive() == {"type": "boubou.input_audio_boundary"}
                await send("input_audio_buffer.speech_started", audio_start_ms=0,
                           item_id="fixture-heard", boubou_hold=hold["event_id"])
                await send("conversation.item.input_audio_transcription.completed",
                           item_id="fixture-heard", content_index=0,
                           transcript=" Come with me. ")
                request = await receive()
                assert request["type"] == "response.create"
                await answer(request["response"]["metadata"], call="wait")
                await expect_disconnect()
                return

            if name in ("session-recording", "session-after-recording-revoked"):
                await send("fixture.queued")
                takes = (
                    ([-32768, -1, 0, 1, 32767], [29] * 8001)
                    if name == "session-recording" else ([31],)
                )
                for pcm in takes:
                    for offset in range(0, len(pcm), 8000):
                        await append(pcm[offset:offset + 8000])
                    assert await receive() == {"type": "boubou.input_audio_boundary"}
                    count("recordings")
                if name == "session-recording":
                    # The runner answers a recording itself. The host must not ask.
                    await send("conversation.item.input_audio_transcription.completed",
                               item_id="fixture-heard", content_index=0,
                               transcript=" Count to two. ")
                    await answer()
                    count("heard")

            # session-typed sends two typed turns on one session. Both reuse the reply id.
            for _ in range(2 if name == "session-typed" else 1):
                item = await receive()
                assert item["type"] == "conversation.item.create"
                assert item["item"] == {
                    "type": "message", "role": "user",
                    "content": [{"type": "input_text", "text": "Count to two."}],
                }
                await send("conversation.item.created", event_id="fixture-item",
                           item=dict(item["item"], id="fixture-question"))
                response = await receive()
                assert response == {"type": "response.create", "response": {
                    "output_modalities": ["audio"], "tools": [], "tool_choice": "none",
                }}
                count("turns")
                if name == "session-crash":
                    (case / "turn-started").touch()
                    await expect_disconnect()
                    return
                if name == "session-model":
                    await send("error", error={"message": PRIVATE})
                    await expect_disconnect()
                    return
                if name == "session-held":
                    # A tap cancels the reply and sends nothing. The held take
                    # that follows is heard and answered.
                    await send("response.created", response={"id": "fixture-cut", "status": "in_progress"})
                    part = dict(response_id="fixture-cut", item_id="fixture-message",
                                output_index=0, content_index=0)
                    pcm = struct.pack("<2880h", *[5] * 2880)  # Enough to start the reply.
                    await send("response.output_audio.delta", delta=base64.b64encode(pcm).decode(), **part)
                    await send("response.output_audio_transcript.delta", delta="One", **part)
                    assert await receive() == {"type": "response.cancel", "event_id": "boubou-stopped"}
                    count("cancels")
                    pcm = struct.pack("<10h", *[9] * 10)
                    await send("response.output_audio.delta", delta=base64.b64encode(pcm).decode(), **part)
                    await send("response.done", response={"id": "fixture-cut", "status": "cancelled"})
                    await append([i % 200 + 1 for i in range(8000)])
                    assert await receive() == {"type": "boubou.input_audio_boundary"}
                    count("recordings")
                    await send("input_audio_buffer.speech_started", audio_start_ms=0,
                               item_id="fixture-heard")
                    await send("conversation.item.input_audio_transcription.completed",
                               item_id="fixture-heard", content_index=0,
                               transcript=" Count to two. ")
                    await answer()
                    count("heard")
                    continue
                if name == "session-interrupt":
                    # The key is pressed during the reply. The host cancels it once
                    # and drops its late output.
                    await send("response.created", response={"id": "fixture-cut", "status": "in_progress"})
                    part = dict(response_id="fixture-cut", item_id="fixture-message",
                                output_index=0, content_index=0)
                    pcm = struct.pack("<2880h", *[5] * 2880)  # Enough to start the reply.
                    await send("response.output_audio.delta", delta=base64.b64encode(pcm).decode(), **part)
                    await send("response.output_audio_transcript.delta", delta="One", **part)
                    assert await receive() == {"type": "response.cancel", "event_id": "boubou-stopped"}
                    count("cancels")
                    pcm = struct.pack("<10h", *[9] * 10)
                    await send("response.output_audio.delta", delta=base64.b64encode(pcm).decode(), **part)
                    await send("response.output_audio_transcript.delta", delta=", two.", **part)
                    await send("response.done", response={"id": "fixture-cut", "status": "cancelled"})
                    continue
                await answer()
            if name == "session-assistance":
                assert await receive() == {"type": "session.update", "session": {
                    "type": "realtime", "decision_model": "enabled", "tools": [], "tool_choice": "auto",
                }}
                assert (case / "Action 语音/model.safetensors").read_bytes() == b"model.safetensors"
                await send("session.updated", session={"id": session_id, "decision_model": "enabled"},
                           decision_model_confirmed=True)
            await expect_disconnect()
        except Exception:
            (case / "fixture-error").touch()
            raise

    if name == "session-delayed":
        wait(case / "connecting")
        time.sleep(0.4)
    async def run():
        async with serve(
            exchange, sock=sock, process_request=handshake, create_connection=CountedConnection,
            compression=None, ping_interval=None, close_timeout=1,
        ):
            while not stop.is_set():
                await asyncio.sleep(0.01)

    asyncio.run(run())


def serve(sock, stop, **options):
    """Stand in only for boubou_realtime.serve in the staged interpreter."""
    case = scenario()
    with (case / "calls").open("ab") as calls:
        calls.write(b"x")
    assert sys.stdin is sys.stdout is sys.stderr is None
    assert not ctypes.windll.kernel32.GetConsoleWindow()
    assert sys.flags.isolated and sys.flags.dont_write_bytecode
    assert sys.orig_argv[1:] == ["-I", "-B", "-m", "boubou_runner", sys.argv[1]]
    assert not os.get_handle_inheritable(int(sys.argv[1])) and not sock.get_inheritable()
    handle, pid = map(int, (case.parent / "sentinel").read_text().split())
    assert ctypes.windll.kernel32.GetProcessId(ctypes.c_void_p(handle)) != pid
    assert not os.environ.get("PATH") and Path(os.environ["USERPROFILE"]) == Path.cwd()
    # The driver's compiled GPU code must outlive the work folder.
    cache = Path(os.environ["CUDA_CACHE_PATH"])
    assert cache.parts[-2:] == ("BouBou", "cuda-cache") and not cache.is_relative_to(Path.cwd())
    assert not set(os.environ).intersection(("BOUBOU_TEST_PIN", "PYTHONPATH", "OPENAI_API_KEY", "CUDA_VISIBLE_DEVICES"))
    if case.name in ("session-assistance", "session-replaced"):
        directory = Path(os.environ.pop("BOUBOU_DECISION_MODEL"))
        assert directory == case / "Action 语音" and not list(directory.iterdir())
    elif case.name == "clean":
        # The folder can appear later, so a game's runner learns its path even while it is missing.
        directory = Path(os.environ.pop("BOUBOU_DECISION_MODEL"))
        assert directory == case.parent / "absent" and not directory.exists()
    else:
        assert "BOUBOU_DECISION_MODEL" not in os.environ
    assert sock.getsockname()[0] == LOOPBACK and not sock.getsockopt(socket.SOL_SOCKET, socket.SO_ACCEPTCONN)
    luid, node = {
        "clean": (0x800000000000004d, 0),
        "plain": (0xffffffff0000004d, 0),
    }.get(case.name, (2**63 + 42, 31))
    assert (options["luid"], options["node"]) == (luid, node)
    key, link = options["runner_key"], options["link_key"]
    assert (link is None) == (case.name == "plain")
    for secret in filter(None, (key.decode(), link)):
        assert all(secret not in value for value in [*sys.orig_argv, *os.environ.values()])
    digest = hashlib.sha256(key + (link or "").encode()).hexdigest()
    (case / "runner").write_text(f"{os.getpid()} {sock.getsockname()[1]} {digest}")
    session = case.name.startswith("session-")
    if not session and case.name not in ("failure", "model", "cancel", "stuck", "loading", "closing"):
        sock.listen()
    child = subprocess.Popen(
        [sys.executable, "-I", "-B", "-m", "boubou_realtime", "child"],
        creationflags=subprocess.CREATE_NO_WINDOW,
    )
    failure = RuntimeError("private-fixture")
    if case.name in ("model", "session-model"):
        failure.exit_status = 71  # As boubou_realtime.ModelStopped has it.
    if case.name in ("failure", "model"):
        wait(case / "fail")
        raise failure
    if session:
        websocket_fixture(sock, stop, case, key.decode(), link)
    else:
        assert stop.wait(45)
    (case / "stopped").touch()
    if case.name == "session-model":
        raise failure
    if case.name in ("stuck", "loading", "closing", "host"):
        time.sleep(120)
    if case.name == "clean":
        child.kill()
        child.wait(timeout=5)
    # Otherwise deliberately leave the descendant behind.


def stage(work, realtime=__file__):
    """Pack and install a runner that uses the file `realtime` as boubou_realtime."""
    source = Path(__file__).resolve().parents[2] / "engines/windows"
    sys.path.insert(0, str(source))
    from build_archive import write_archive
    from test_archive import FILES

    root = work / "stage"
    for name, data in FILES.items():
        path = root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data)
    runtime, py = Path(sys.base_prefix), root / "py"
    for path in (runtime / "pythonw.exe", *runtime.glob("*.dll")):
        shutil.copyfile(path, py / path.name)
    lock = work / "fixture-requirements.txt"
    pin, = (line for line in (source / "requirements.lock").read_text().splitlines()
            if line.startswith("websockets=="))
    lock.write_text(pin + "\n", encoding="utf-8")
    wheels = work / "wheels"
    subprocess.run([
        sys.executable, "-I", "-m", "pip", "--isolated", "--disable-pip-version-check", "download",
        "--only-binary=:all:", "--require-hashes", "--no-deps", "-r", lock, "-d", wheels,
    ], check=True)
    wheel, = wheels.glob("websockets-*.whl")
    with zipfile.ZipFile(wheel) as archive:
        archive.extractall(py)
    paths = (".", runtime / "Lib", runtime / "DLLs", runtime / "python311.zip")
    (py / "python311._pth").write_text("\n".join(map(str, paths)), encoding="utf-8")
    shutil.copyfile(source / "boubou_runner.py", py / "boubou_runner.py")
    shutil.copyfile(realtime, py / "boubou_realtime.py")
    write_archive(root, work / "pair")
    root.rename(work / "Moved 语音")
    return hashlib.sha256((work / "pair/index.json").read_bytes()).hexdigest()


@contextmanager
def observe(pid):
    # Keep the original process object, even if Windows reuses its PID.
    handle = _winapi.OpenProcess(0x00100001, False, int(pid))  # SYNCHRONIZE | PROCESS_TERMINATE
    try:
        assert _winapi.WaitForSingleObject(handle, 0) == _winapi.WAIT_TIMEOUT
        yield handle
    finally:
        if _winapi.WaitForSingleObject(handle, 0) == _winapi.WAIT_TIMEOUT:
            _winapi.TerminateProcess(handle, 1)
            _winapi.WaitForSingleObject(handle, 5000)
        _winapi.CloseHandle(handle)


def check_port(port, *, occupied):
    with socket.socket() as probe:
        try:
            probe.bind((LOOPBACK, int(port)))
        except OSError as error:
            if not occupied or error.winerror not in (10013, 10048):
                raise
        else:
            assert not occupied, "The fixture lost its reserved port"


def exercise(case, host):
    name = case.name
    session = name.startswith("session-")
    wait(case / "started", host)
    wait(case / "listening", host)
    runner, port, digest = (case / "runner").read_text().split()
    child, child_port = (case / "child").read_text().split()
    assert (case / "expected").read_text() == f"{port} {digest}"
    with observe(runner) as process, observe(child) as descendant_process:
        for active in (port, child_port):
            check_port(active, occupied=True)
        if name == "host":
            host.kill()
            host.wait(timeout=5)
        elif name == "crash":
            _winapi.TerminateProcess(process, 42)
        elif name in ("failure", "model"):
            (case / "fail").touch()
        else:
            (case / "action").touch()
        if name == "session-cancelled":
            wait(case / "update", host)
            (case / "cancel").touch()
        elif name == "session-crash":
            wait(case / "turn-started", host)
            _winapi.TerminateProcess(process, 42)
        if name in ("clean", "plain") or session:
            wait(case / "done", host)
        # Cleanup must be autonomous in the cases where the host stays
        # outside Owner::check and Owner::stop.
        deadline = time.monotonic() + (20 if name == "stuck" else 10)
        for handle in (process, descendant_process):
            millis = max(0, int((deadline - time.monotonic()) * 1000))
            assert _winapi.WaitForSingleObject(handle, millis) == _winapi.WAIT_OBJECT_0, name
        check_port(child_port, occupied=False)
        if session:
            # An accepted connection can keep an exclusive address in TIME_WAIT.
            # Check the Realtime listener directly after both processes exit.
            with socket.socket() as probe:
                # Windows repeats a refused SYN for two seconds. SIO_TCP_INITIAL_RTO turns that off:
                # TCP_INITIAL_RTO_PARAMETERS with the usual round trip time and no retransmission.
                no_retry = struct.pack("<HBx", 0xFFFF, 0xFE)
                winsock = ctypes.WinDLL("ws2_32", use_last_error=True)
                if winsock.WSAIoctl(ctypes.c_void_p(probe.fileno()), ctypes.c_uint32(0x98000011), no_retry,
                                    len(no_retry), None, 0, ctypes.byref(ctypes.c_uint32()), None, None):
                    raise ctypes.WinError(ctypes.get_last_error())
                probe.settimeout(5)
                result = probe.connect_ex((LOOPBACK, int(port)))
                assert result == 10061, f"{name}: expected WSAECONNREFUSED, got {result}"
        else:
            check_port(port, occupied=False)
    assert (case / "calls").read_bytes() == b"x"
    if session:
        assert not (case / "bad-request").exists()
        assert not (case / "fixture-error").exists()
        accepts = (case / "accepts").read_bytes()
        if name == "session-busy":
            assert len(accepts) > 2
        else:
            expected = {"session-replaced": b"xxx", "session-link": b"xxxx"}.get(name, b"x")
            assert accepts == expected
        turns = case / "turns"
        if name in ("session-refused", "session-withheld", "session-wrong-audio",
                    "session-cancelled", "session-recording-revoked", "session-busy"):
            assert not turns.exists()
        else:
            assert turns.read_bytes() == (b"xx" if name == "session-typed" else b"x")
        if name == "session-recording-revoked":
            assert (case / "audio-prefix").exists()
            assert not (case / "recordings").exists()
        if name == "session-recording":
            assert (case / "recordings").read_bytes() == b"xx"
        if name == "session-held":
            assert (case / "recordings").read_bytes() == b"x"
        if name in ("session-recording", "session-held"):
            assert (case / "heard").read_bytes() == b"x"
        else:
            assert not (case / "heard").exists()
        if name in ("session-interrupt", "session-held"):
            assert (case / "cancels").read_bytes() == b"x"
        else:
            assert not (case / "cancels").exists()
        if name == "session-after-recording-revoked":
            assert (case / "recordings").read_bytes() == b"x"
        assert (case / "update").exists() == (name != "session-refused")
    if name != "host":
        assert host.poll() is None
        assert (case / "stopped").exists() == (name not in ("failure", "model", "crash", "session-crash"))
        if name == "cancel":
            (case / "retired").touch()
        elif name in ("failure", "model", "crash"):
            (case / "action").touch()
        wait(case / "done", host)
        (case / "next").touch()


def check(exe, work):
    pin = stage(work)
    for name in (*CASES, *NO_LAUNCH):
        (work / name).mkdir()
    sentinel = subprocess.Popen([sys.executable, "-I", "-B", "-c", "import time; time.sleep(300)"],
                                creationflags=subprocess.CREATE_NO_WINDOW)
    try:
        env = dict(os.environ, BOUBOU_TEST_PIN=pin, BOUBOU_TEST_SENTINEL=str(sentinel.pid),
                   BOUBOU_DECISION_MODEL="private-fixture",
                   BOUBOU_TEST_CASES=" ".join(CASES), TEMP=str(work), TMP=str(work),
                   PYTHONPATH="private-fixture", OPENAI_API_KEY="private-fixture", CUDA_VISIBLE_DEVICES="-1")
        host = subprocess.Popen(
            [exe, "--ignored", "--exact", "host::runner::tests::owner_fixture"],
            cwd=work, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT, creationflags=subprocess.CREATE_NO_WINDOW,
        )
        try:
            for name in CASES:
                exercise(work / name, host)
                assert sentinel.poll() is None
                print(f"{name} passed", flush=True)
            assert all(not any((work / name).iterdir()) for name in NO_LAUNCH)
        finally:
            if host.poll() is None:
                host.kill()
            output, _ = host.communicate(timeout=10)
            assert b"private-fixture" not in output
    finally:
        sentinel.kill()
        sentinel.wait(timeout=5)


def test_executable():
    result = subprocess.check_output([
        "cargo", "test", "--locked", "--target", "x86_64-pc-windows-msvc",
        "-p", "boubou-game-link", "--lib", "--no-run", "--message-format=json",
    ])
    exe, = (item["executable"] for item in map(json.loads, result.splitlines())
            if item.get("executable") and item["target"]["name"] == "boubou_game_link" and item["target"]["kind"] == ["lib"] and item["profile"]["test"])
    return Path(exe)


if __name__ == "__main__":
    if sys.argv[1:] == ["child"]:
        descendant()
    else:
        assert sys.version_info[:2] == (3, 11) and sys.maxsize > 2**32
        exe = Path(sys.argv[1]).absolute() if len(sys.argv) > 1 else test_executable()
        with TemporaryDirectory() as work:
            check(exe, Path(work))
