"""Check the Windows owner handoff without starting a model or loading speech."""

import os
import platform
import runpy
import shutil
import socket
import struct
import subprocess
import sys
import time
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import MagicMock, Mock, patch

import boubou_runner

if sys.platform == "win32":
    import _winapi
    import msvcrt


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
        self.assertEqual(boubou_runner._receive(42), (b"BBR1", LUID, 31, 1, KEY, LINK.decode(), bytes(628)))

    def test_short_reads_do_not_reset_the_deadline(self):
        self.api.PeekNamedPipe.return_value = (1, 0)
        self.api.ReadFile.return_value = (b"B", 0)
        with patch.object(time, "monotonic", side_effect=[0, 1, 9, 10]), self.assertRaises(TimeoutError):
            boubou_runner._receive(42)
        self.assertEqual(self.api.ReadFile.call_count, 2)

    def test_final_read_must_finish_before_the_deadline(self):
        data = record()
        self.api.PeekNamedPipe.return_value = (len(data), 0)
        self.api.ReadFile.return_value = (data, 0)
        with patch.object(time, "monotonic", side_effect=[0, 9, 11]), self.assertRaises(TimeoutError):
            boubou_runner._receive(42)

    def test_invalid_records(self):
        for data in (
            record(version=b"BBR2"), record(luid=0), record(node=32), record(port=0),
            record(key=b"F" * 64), record(key=KEY[:-1]), record(link=LINK[:-1]),
            record(link=b"F" * 32), record(link=b"\xff" * 32), record() + b"x",
        ):
            self.api.PeekNamedPipe.return_value = (len(data), 0)
            self.api.ReadFile.return_value = (data, 0)
            with self.assertRaises(ValueError):
                boubou_runner._receive(42)

    def test_speech_handoff_is_distinct_from_realtime(self):
        for data, accepted in (
            (record(version=b"BBS1", luid=0, node=0, link=bytes(32)), True),
            (record(version=b"BBT1", luid=0, node=0, link=bytes(32)), True),
            (record(version=b"BBC1", luid=0, node=0, link=bytes(32)), True),
            (record(version=b"BBC1", luid=1, node=0, link=bytes(32)), False),
            (record(version=b"BBC1", luid=0, node=1, link=bytes(32)), False),
            (record(version=b"BBC1", luid=0, node=0, link=LINK), False),
            (record(version=b"BBC1", luid=0, node=0, link=bytes(32), port=0), False),
            (record(version=b"BBC1", luid=0, node=0, link=bytes(32), key=b"F" * 64), False),
            (record(version=b"BBT1", luid=1, node=0, link=bytes(32)), False),
            (record(version=b"BBT1", luid=0, node=1, link=bytes(32)), False),
            (record(version=b"BBT1", luid=0, node=0, link=LINK), False),
            (record(version=b"BBS1", luid=1, node=0, link=bytes(32)), False),
            (record(version=b"BBS1", luid=0, node=1, link=bytes(32)), False),
            (record(version=b"BBS1", luid=0, node=0, link=LINK), False),
            (record(version=b"BBS1", luid=0, node=0, link=bytes(32), port=0), False),
            (record(version=b"BBS1", luid=0, node=0, link=bytes(32), key=b"F" * 64), False),
            (record(version=b"BBR1", luid=0, node=0, link=bytes(32)), False),
            (record(version=b"BBR2", luid=0, node=0, link=bytes(32)), False),
            (record(), True),
        ):
            with self.subTest(data=data[:13]):
                self.api.PeekNamedPipe.return_value = (len(data), 0)
                self.api.ReadFile.return_value = (data, 0)
                if accepted:
                    result = boubou_runner._receive(42)
                    self.assertEqual(len(result), 7)
                    self.assertEqual(result[0], data[:4])
                    self.assertEqual(result[1], LUID if data.startswith(b"BBR1") else 0)
                else:
                    with self.assertRaises(ValueError):
                        boubou_runner._receive(42)

    def test_speech_dispatch_and_closed_owner_do_not_import_realtime(self):
        sock = MagicMock()
        sock.__enter__.return_value = sock
        sock.family, sock.type, sock.proto = socket.AF_INET, socket.SOCK_STREAM, socket.IPPROTO_TCP
        sock.getsockname.return_value = ("127.0.0.1", 1234)
        sock.getpeername.side_effect = OSError
        sock.getsockopt.side_effect = lambda level, option: (
            socket.SOCK_STREAM if option == socket.SO_TYPE else 0 if option == socket.SO_ACCEPTCONN else 1
        )
        serve = Mock()
        speech = Mock(serve_speech=serve)
        with (patch.object(socket, "SO_EXCLUSIVEADDRUSE", 0x7FFF, create=True),
              patch.object(socket, "fromshare", return_value=sock, create=True),
              patch.object(boubou_runner, "_receive", return_value=(b"BBS1", 0, 0, 1234, KEY, None, bytes(628))),
              patch.object(boubou_runner, "_owner_open", return_value=True),
              patch.dict(sys.modules, {"boubou_speech": speech, "boubou_realtime": None}),
              patch.object(platform, "_syscmd_ver", platform._syscmd_ver)):
            boubou_runner._run(42)
        serve.assert_called_once()
        self.assertIs(serve.call_args.args[0], sock)
        self.assertEqual(serve.call_args.args[2:], (Path(sys.executable).parent.parent / "tts", KEY))
        sock.__exit__.assert_called_once()

        serve.reset_mock()
        with (patch.object(socket, "SO_EXCLUSIVEADDRUSE", 0x7FFF, create=True),
              patch.object(socket, "fromshare", return_value=sock, create=True),
              patch.object(boubou_runner, "_receive", return_value=(b"BBS1", 0, 0, 1234, KEY, None, bytes(628))),
              patch.object(boubou_runner, "_owner_open", return_value=False),
              patch.dict(sys.modules, {"boubou_speech": None, "boubou_realtime": None}),
              patch.object(platform, "_syscmd_ver", platform._syscmd_ver)):
            boubou_runner._run(42)
        serve.assert_not_called()

    def test_transcription_dispatch_uses_stt_without_realtime(self):
        sock = MagicMock()
        sock.__enter__.return_value = sock
        sock.family, sock.type, sock.proto = socket.AF_INET, socket.SOCK_STREAM, socket.IPPROTO_TCP
        sock.getsockname.return_value = ("127.0.0.1", 1234)
        sock.getpeername.side_effect = OSError
        sock.getsockopt.side_effect = lambda level, option: (
            socket.SOCK_STREAM if option == socket.SO_TYPE else 0 if option == socket.SO_ACCEPTCONN else 1
        )
        serve = Mock()
        with (patch.object(socket, "SO_EXCLUSIVEADDRUSE", 0x7FFF, create=True),
              patch.object(socket, "fromshare", return_value=sock, create=True),
              patch.object(boubou_runner, "_receive",
                           return_value=(b"BBT1", 0, 0, 1234, KEY, None, bytes(628))),
              patch.object(boubou_runner, "_owner_open", return_value=True),
              patch.dict(sys.modules, {"boubou_speech": Mock(serve_transcription=serve),
                                       "boubou_realtime": None}),
              patch.object(platform, "_syscmd_ver", platform._syscmd_ver)):
            boubou_runner._run(42)
        serve.assert_called_once()
        self.assertIs(serve.call_args.args[0], sock)
        self.assertEqual(serve.call_args.args[2:], (Path(sys.executable).parent.parent / "stt", KEY))

    def test_combined_dispatch_uses_both_model_directories(self):
        sock = MagicMock()
        sock.__enter__.return_value = sock
        sock.family, sock.type, sock.proto = socket.AF_INET, socket.SOCK_STREAM, socket.IPPROTO_TCP
        sock.getsockname.return_value = ("127.0.0.1", 1234)
        sock.getpeername.side_effect = OSError
        sock.getsockopt.side_effect = lambda level, option: (
            socket.SOCK_STREAM if option == socket.SO_TYPE else 0 if option == socket.SO_ACCEPTCONN else 1
        )
        serve = Mock()
        with (patch.object(socket, "SO_EXCLUSIVEADDRUSE", 0x7FFF, create=True),
              patch.object(socket, "fromshare", return_value=sock, create=True),
              patch.object(boubou_runner, "_receive",
                           return_value=(b"BBC1", 0, 0, 1234, KEY, None, bytes(628))),
              patch.object(boubou_runner, "_owner_open", return_value=True),
              patch.dict(sys.modules, {"boubou_speech": Mock(serve_speech_transcription=serve),
                                       "boubou_realtime": None}),
              patch.object(platform, "_syscmd_ver", platform._syscmd_ver)):
            boubou_runner._run(42)
        serve.assert_called_once()
        self.assertIs(serve.call_args.args[0], sock)
        root = Path(sys.executable).parent.parent
        self.assertEqual(serve.call_args.args[2:], (root / "tts", root / "stt", KEY))

    def test_speech_reservation_rejects_nonloopback_listening_or_connected_socket(self):
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            boubou_runner.check_reservation(sock, "speech")
            sock.listen()
            with self.assertRaisesRegex(ValueError, "Invalid Windows speech socket"):
                boubou_runner.check_reservation(sock, "speech")

        sock = Mock(family=socket.AF_INET, type=socket.SOCK_STREAM, proto=socket.IPPROTO_TCP)
        sock.getsockname.return_value = ("127.0.0.1", 1234)
        sock.getsockopt.side_effect = lambda level, option: socket.SOCK_STREAM if option == socket.SO_TYPE else 0
        sock.getpeername.side_effect = OSError
        for attribute, value in (("family", socket.AF_INET6), ("type", socket.SOCK_DGRAM),
                                 ("proto", socket.IPPROTO_UDP)):
            with self.subTest(attribute=attribute), patch.object(sock, attribute, value):
                with self.assertRaisesRegex(ValueError, "Invalid Windows speech socket"):
                    boubou_runner.check_reservation(sock, "speech")
        sock.getsockname.return_value = ("192.0.2.1", 1234)
        with self.assertRaisesRegex(ValueError, "Invalid Windows speech socket"):
            boubou_runner.check_reservation(sock, "speech")
        sock.getsockname.return_value = ("127.0.0.1", 1234)
        sock.getpeername.side_effect = None
        sock.getpeername.return_value = ("127.0.0.1", 4321)
        with self.assertRaisesRegex(ValueError, "Invalid Windows speech socket"):
            boubou_runner.check_reservation(sock, "speech")

    def test_only_one_decimal_handle(self):
        inherit = self.enterContext(patch.object(os, "set_handle_inheritable", create=True))
        for args in ([], ["0"], ["-1"], ["+5"], ["1_0"], [" 8"], ["８"], [str(2**64)], ["12", "other"]):
            with patch.object(sys, "argv", ["boubou_runner", *args]), self.assertRaises(ValueError):
                boubou_runner.main()
        inherit.assert_not_called()

    def test_only_the_status_leaves_the_runner(self):
        stopped = RuntimeError("private-fixture")
        stopped.exit_status = 71
        api = Mock()
        for error, status in ((stopped, 71), (RuntimeError("private-fixture"), 1), (SystemExit("private-fixture"), 1)):
            api.GetFileType.side_effect = error
            with (self.subTest(status=status), patch.dict(sys.modules, {"_winapi": api}),
                  patch.object(sys, "platform", "win32"), patch.object(sys, "argv", ["boubou_runner", "8"]),
                  patch.object(os, "set_handle_inheritable", create=True), self.assertRaises(SystemExit) as ended):
                runpy.run_path(boubou_runner.__file__, run_name="__main__")
            self.assertEqual(ended.exception.code, status)


if __name__ == "boubou_realtime":
    # Check version detection at import time, before serve() runs.
    def no_shell(event, args):
        if event == "subprocess.Popen":
            raise AssertionError("Unexpected child process")

    sys.addaudithook(no_shell)
    assert platform.win32_ver()[1] == ".".join(map(str, sys.getwindowsversion().platform_version))
    import h11
    from _installed_realtime import check_reservation

    assert Path(h11.__file__).is_relative_to(Path(boubou_runner.__file__).parents[2] / "deps.zip")
    if Path.cwd().name in ("closed", "closed-listener"):
        # Lose the owner after a complete handoff but before entering serve().
        Path("importing").touch()
        deadline = time.monotonic() + 10
        while not Path("released").exists():
            assert time.monotonic() < deadline
            time.sleep(0.01)


def serve(sock, stop, **options):
    """Stand in for the service in the test interpreter only."""
    with open("calls", "ab") as calls:
        calls.write(b"x")
    assert sys.stdin is sys.stdout is sys.stderr is None
    assert not os.get_handle_inheritable(int(sys.argv[1])) and not sock.get_inheritable()
    assert sock.getsockname()[0] == "127.0.0.1" and not sock.getsockopt(socket.SOL_SOCKET, socket.SO_ACCEPTCONN)
    root = Path(__file__).parent.parent
    case = Path.cwd().name
    assert options == dict(
        server_dir=root / "llm", model_dir=root / "model", parakeet_dir=root / "stt",
        pocket_dir=root / "tts", vad_dir=root / "vad", luid=LUID, node=31, runner_key=KEY,
        link_key=None if case == "standalone" else LINK.decode(),
    )
    Path("starting").touch()
    if case == "failure":
        raise RuntimeError("private-fixture")
    assert stop.wait(10)
    Path("stopped").touch()


@unittest.skipUnless(sys.platform == "win32" and Path(sys.executable).with_name("python311._pth").is_file(),
                     "requires the private Windows interpreter")
class WindowsRunnerTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        runtime = Path(sys.executable).parent
        cls.py = Path(cls.enterClassContext(TemporaryDirectory())) / "Moved 语音" / "py"
        cls.py.mkdir(parents=True)
        # Reuse the installed libraries and runner. Substitute only the service
        # in a disposable copy of the interpreter, keeping the real command line.
        for path in (runtime / "pythonw.exe", *runtime.glob("*.dll")):
            shutil.copyfile(path, cls.py / path.name)
        paths = (runtime / "Lib", runtime / "DLLs", runtime / "deps.zip", cls.py, runtime / "Lib/site-packages")
        (cls.py / "python311._pth").write_text("\n".join(map(str, paths)), encoding="utf-8")
        shutil.copyfile(runtime / "Lib/site-packages/boubou_realtime.py", cls.py / "_installed_realtime.py")
        shutil.copyfile(__file__, cls.py / "boubou_realtime.py")

    def transfer(self, case):
        work = Path(self.enterContext(TemporaryDirectory())) / case
        work.mkdir()
        sock = self.enterContext(socket.socket())
        if case != "nonexclusive":
            sock.setsockopt(socket.SOL_SOCKET, socket.SO_EXCLUSIVEADDRUSE, 1)
        sock.bind(("127.0.0.1", 0))
        if case == "closed-listener":
            sock.listen()
        address = sock.getsockname()
        rd, wr = os.pipe()
        reader = self.enterContext(os.fdopen(rd, "rb", buffering=0))
        writer = self.enterContext(os.fdopen(wr, "wb", buffering=0))
        handle = msvcrt.get_osfhandle(rd)
        startup = subprocess.STARTUPINFO(lpAttributeList={"handle_list": [handle]})
        startup.dwFlags |= subprocess.STARTF_USESTDHANDLES
        startup.hStdInput = startup.hStdOutput = startup.hStdError = 0
        os.set_handle_inheritable(handle, True)
        process = subprocess.Popen(
            [self.py / "pythonw.exe", "-I", "-B", "-m", "boubou_runner", str(handle)],
            cwd=work, startupinfo=startup, close_fds=True, creationflags=subprocess.CREATE_NO_WINDOW,
        )

        def wait_for(ready):
            deadline = time.monotonic() + 10
            while not ready():
                self.assertIsNone(process.poll())
                self.assertLess(time.monotonic(), deadline)
                time.sleep(0.01)

        try:
            share = sock.share(process.pid)
            sock.close()
            self.assertEqual(len(share), 628)
            port = address[1] % 65535 + 1 if case == "wrong-port" else address[1]
            data = record(share, port, link=bytes(32) if case == "standalone" else LINK)
            if case == "split":
                writer.write(data[:7])
                # Wait until this prefix has really been consumed by the child.
                wait_for(lambda: not _winapi.PeekNamedPipe(handle)[0])
                data = data[7:]
            reader.close()
            writer.write(data[:-1] if case == "truncated" else data)
            if case in ("split", "standalone", "extra"):
                wait_for((work / "starting").exists)
            if case == "extra":
                writer.write(b"x")
            elif case in ("closed", "closed-listener"):
                wait_for((work / "importing").exists)
                writer.close()
                (work / "released").touch()
            elif case in ("split", "standalone", "truncated"):
                writer.close()
            expected = 0 if case in ("split", "standalone", "closed") else 1
            self.assertEqual(process.wait(timeout=15), expected)
        finally:
            if process.poll() is None:
                process.kill()
                process.wait(timeout=10)

        if case in ("wrong-port", "nonexclusive", "truncated", "closed", "closed-listener"):
            self.assertFalse((work / "calls").exists())
        else:
            self.assertEqual((work / "calls").read_bytes(), b"x")
            self.assertTrue((work / "starting").exists())
            self.assertEqual((work / "stopped").exists(), case != "failure")
        with socket.socket() as probe:
            probe.bind(address)

    def test_owner_stop_during_startup(self):
        self.transfer("closed")
        self.transfer("split")
        self.transfer("standalone")

    def test_rejected_handoffs_and_service_failure(self):
        for case in ("truncated", "wrong-port", "nonexclusive", "closed-listener", "extra", "failure"):
            with self.subTest(case=case):
                self.transfer(case)
