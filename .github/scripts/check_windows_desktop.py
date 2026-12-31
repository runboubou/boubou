"""Check the real Windows tray, service discovery, paused game and owner lifetime without model downloads."""

import ctypes
import json
import msvcrt
import os
import re
import socket
import struct
import subprocess
import sys
import threading
import time
import winreg
from contextlib import contextmanager
from ctypes import wintypes
from pathlib import Path
from tempfile import TemporaryDirectory

from check_windows_host import api, check_acl, local_client

CLASS = "BouBou.Desktop"
RUN = r"Software\Microsoft\Windows\CurrentVersion\Run"
OWN = r"Software\BouBou"
OFFERED = "StartWithWindowsOffered"
PAUSE = "SetupPaused"
PROGRAMS = OWN + r"\VoicePrograms"
READER = "com.example.reader"
PRIVATE = ["com.example", "private", "Someone"]
WM_GETTEXT = 0x000D
WM_CLOSE = 0x0010
WM_COMMAND = 0x0111
WM_KEYDOWN = 0x0100
VK_RETURN = 0x0D
VK_ESCAPE = 0x1B
VK_DOWN = 0x28
MENU_CLASS = "BouBou.Menu"
DIALOG_CLASS = "#32770"
IMAGE_SUBSYSTEM_WINDOWS_GUI = 2

REPORTS, LICENSES = "Open reports folder", "Licenses"


def menu_with(status, *said):
    return ["BouBou", status, "", *said, *([""] if said else []), "More", "Quit BouBou"]


QUIET = menu_with("Ready")
WRONG_OPTIONS = ["Some start options are missing or wrong.", "Check the game folder and voice program options."]
WRONG_PROGRAM = ["BouBou cannot use a program given for voice.",
                 "Use --voice-program <APP ID>=<PATH TO EXE>, once per app."]
FAILED = ["Game Link stopped Retry"]

user32 = ctypes.WinDLL("user32", use_last_error=True)
user32.FindWindowW.argtypes = [wintypes.LPCWSTR, wintypes.LPCWSTR]
user32.FindWindowW.restype = wintypes.HWND
user32.FindWindowExW.argtypes = [wintypes.HWND, wintypes.HWND, wintypes.LPCWSTR, wintypes.LPCWSTR]
user32.FindWindowExW.restype = wintypes.HWND
user32.PostMessageW.argtypes = [wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM]
user32.PostMessageW.restype = wintypes.BOOL
user32.SendMessageW.argtypes = [wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM]
user32.SendMessageW.restype = wintypes.HMENU
user32.GetDlgItem.argtypes = [wintypes.HWND, ctypes.c_int]
user32.GetDlgItem.restype = wintypes.HWND
user32.IsWindowVisible.argtypes = [wintypes.HWND]
user32.IsWindowVisible.restype = wintypes.BOOL
user32.RegisterWindowMessageW.argtypes = [wintypes.LPCWSTR]
user32.RegisterWindowMessageW.restype = wintypes.UINT
user32.GetWindowThreadProcessId.argtypes = [wintypes.HWND, ctypes.POINTER(wintypes.DWORD)]
user32.GetWindowThreadProcessId.restype = wintypes.DWORD
user32.GetWindowDpiAwarenessContext.argtypes = [wintypes.HWND]
user32.GetWindowDpiAwarenessContext.restype = ctypes.c_void_p
user32.GetAwarenessFromDpiAwarenessContext.argtypes = [ctypes.c_void_p]
user32.GetAwarenessFromDpiAwarenessContext.restype = ctypes.c_int
DPI_AWARENESS_SYSTEM_AWARE = 1
shell32 = ctypes.WinDLL("shell32", use_last_error=True)

NIM_MODIFY, NIM_DELETE = 1, 2
ICON_ID = 1


class NotifyIconData(ctypes.Structure):
    _fields_ = [
        ("cbSize", wintypes.DWORD),
        ("hWnd", wintypes.HWND),
        ("uID", wintypes.UINT),
        ("uFlags", wintypes.UINT),
        ("uCallbackMessage", wintypes.UINT),
        ("hIcon", wintypes.HICON),
        ("szTip", wintypes.WCHAR * 128),
        ("dwState", wintypes.DWORD),
        ("dwStateMask", wintypes.DWORD),
        ("szInfo", wintypes.WCHAR * 256),
        ("uVersion", wintypes.UINT),
        ("szInfoTitle", wintypes.WCHAR * 64),
        ("dwInfoFlags", wintypes.DWORD),
        ("guidItem", ctypes.c_byte * 16),
        ("hBalloonIcon", wintypes.HICON),
    ]


def icon(window, action):
    """Whether the shell accepts `action` for the owner's icon, which it does only if it exists."""
    data = NotifyIconData(cbSize=ctypes.sizeof(NotifyIconData), hWnd=window, uID=ICON_ID)
    return bool(shell32.Shell_NotifyIconW(action, ctypes.byref(data)))


def subsystem(exe):
    data = exe.read_bytes()
    (pe,) = struct.unpack_from("<I", data, 0x3C)
    if data[pe:pe + 4] != b"PE\0\0":
        raise AssertionError("Not a PE image")
    (value,) = struct.unpack_from("<H", data, pe + 24 + 68)
    return value


def value(key, name):
    try:
        with winreg.OpenKey(winreg.HKEY_CURRENT_USER, key) as handle:
            return winreg.QueryValueEx(handle, name)
    except FileNotFoundError:
        return None


def restore(key, name, saved):
    with winreg.CreateKey(winreg.HKEY_CURRENT_USER, key) as handle:
        if saved is not None:
            winreg.SetValueEx(handle, name, 0, saved[1], saved[0])
            return
        try:
            winreg.DeleteValue(handle, name)
        except FileNotFoundError:
            pass


def menu_of(pid):
    """The visible popup menu that belongs to process `pid`, if any."""
    menu = user32.FindWindowW(MENU_CLASS, None)
    if not menu or not user32.IsWindowVisible(menu):
        return None
    owner = wintypes.DWORD()
    user32.GetWindowThreadProcessId(menu, ctypes.byref(owner))
    return menu if owner.value == pid else None


def wait(condition, what, seconds=20):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        value = condition()
        if value:
            return value
        time.sleep(0.1)
    raise AssertionError(f"Timed out waiting for {what}")


LAUNCHED = []


def start(exe, env, *options):
    process = subprocess.Popen([exe, *options], env=env, stdin=subprocess.DEVNULL,
                               stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    LAUNCHED.append(process)
    return process


def end_launched():
    """End what a failed check left running, so nothing holds the folder or the registry."""
    for process in LAUNCHED:
        if process.poll() is None:
            process.kill()
            process.communicate()


def launch(exe, env, *options):
    owner = start(exe, env, *options)
    window = wait(lambda: user32.FindWindowW(CLASS, None), "the owner window")
    if "--background" not in options:
        dismiss(owner, wait(lambda: menu_of(owner.pid), "the initial menu"))
    return owner, window


def close(owner, window):
    if not user32.PostMessageW(window, WM_CLOSE, 0, 0):
        raise ctypes.WinError(ctypes.get_last_error())
    if owner.wait(timeout=20) != 0:
        raise AssertionError("The owner must exit successfully when closed")
    out, err = owner.communicate()
    if out or err:
        raise AssertionError("The owner must not write to standard output or error")


def control_text(window):
    text = ctypes.create_unicode_buffer(512)
    user32.SendMessageW(window, WM_GETTEXT, len(text), ctypes.addressof(text))
    return text.value


def rows(menu):
    """The native labels and buttons, in creation order."""
    texts = []
    child = None
    while child := user32.FindWindowExW(menu, child, None, None):
        texts.append(control_text(child))
    return texts


class GuiThreadInfo(ctypes.Structure):
    _fields_ = [("size", wintypes.DWORD), ("flags", wintypes.DWORD),
                ("active", wintypes.HWND), ("focus", wintypes.HWND),
                ("other", wintypes.HWND * 4), ("caret", wintypes.RECT)]


def highlighted(menu):
    info = GuiThreadInfo(ctypes.sizeof(GuiThreadInfo))
    thread = user32.GetWindowThreadProcessId(menu, None)
    if thread and user32.GetGUIThreadInfo(thread, ctypes.byref(info)) and info.focus:
        return control_text(info.focus)
    return None


def press(menu, key, done, what):
    user32.PostMessageW(menu, WM_KEYDOWN, key, 0)
    wait(done, what)


def dismiss(owner, menu):
    press(menu, VK_ESCAPE, lambda: not menu_of(owner.pid), "Escape to dismiss the menu")


def open_menu(exe, env, owner):
    """Open the owner's menu with a second launch."""
    if menu_of(owner.pid):
        raise AssertionError("The menu must stay closed until someone asks for it")
    if start(exe, env).wait(timeout=20) != 0:
        raise AssertionError("A second launch must exit successfully")
    return wait(lambda: menu_of(owner.pid), "the menu")


def opened(exe, env, owner):
    """What the owner's menu says."""
    menu = open_menu(exe, env, owner)
    said = rows(menu)
    dismiss(owner, menu)
    return said


def choose(exe, env, owner, row):
    """Use the keyboard to choose one menu row."""
    menu = open_menu(exe, env, owner)

    def select(label, done):
        for _ in rows(menu):
            at = highlighted(menu)
            if at == label:
                press(menu, VK_RETURN, done, f"Enter to choose {label}")
                return
            press(menu, VK_DOWN, lambda: highlighted(menu) != at, "Down to move the highlight")
        raise AssertionError(f"Down must reach {label} in {rows(menu)}")

    if row in (REPORTS, LICENSES):
        select("More", lambda: row in rows(menu))
        select(row, lambda: not menu_of(owner.pid))
    else:
        select(row, lambda: row not in rows(menu))
        dismiss(owner, menu)


def message(owner):
    """The owner's message box and its text, if it shows one."""
    box = user32.FindWindowW(DIALOG_CLASS, "BouBou")
    pid = wintypes.DWORD()
    user32.GetWindowThreadProcessId(box, ctypes.byref(pid))
    if not box or pid.value != owner.pid:
        return None
    said, label = "", None
    while label := user32.FindWindowExW(box, label, "Static", None):
        text = ctypes.create_unicode_buffer(512)
        user32.SendMessageW(label, WM_GETTEXT, len(text), ctypes.addressof(text))
        said += text.value
    return (box, said) if said else None


def notice(owner):
    """The text of the owner's message box, if it shows one. Closes it."""
    if found := message(owner):
        user32.PostMessageW(found[0], WM_CLOSE, 0, 0)
        return found[1]
    return None


def folder_windows(folder, close=False):
    """How many Explorer windows show `folder`. It can also close them, and no others."""
    script = ("$shown = @((New-Object -ComObject Shell.Application).Windows() |"
              " Where-Object { $_.Document.Folder.Self.Path -in $env:BOUBOU_FOLDER, $env:BOUBOU_LONG }); "
              + ("$shown | ForEach-Object { $_.Quit() }; " if close else "") + "$shown.Count")
    shown = subprocess.run(["powershell", "-NoProfile", "-NonInteractive", "-Command", script],
                           # Explorer can show the long name of a folder that was given by a short one.
                           env=dict(os.environ, BOUBOU_FOLDER=str(folder), BOUBOU_LONG=str(folder.resolve())),
                           stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, text=True, check=True, timeout=60)
    return int(shown.stdout)


def removed(folder):
    """Remove an empty folder. Only a later call finds it gone, because Windows can
    keep it until the last program lets go."""
    try:
        folder.rmdir()
    except FileNotFoundError:
        return True
    except OSError:
        pass
    return False


@contextmanager
def no_reports():
    """Move this user's own reports away for a while. The app asks Windows where they are and
    ignores LOCALAPPDATA."""
    folder = Path(os.environ["LOCALAPPDATA"], "boubou", "reports")
    kept = folder.with_name("reports-kept-by-check")
    if os.path.lexists(kept):
        raise AssertionError(f"An earlier check left reports in {kept}. Move them back to {folder}")
    if existed := os.path.lexists(folder):
        folder.rename(kept)
    try:
        yield folder
    finally:
        wait(lambda: removed(folder), "the check's own reports folder to go."
             f" Any earlier reports are in {kept}")
        if existed:
            kept.rename(folder)


def check_reports(exe, env):
    """The menu creates and opens the reports folder, or says why it can't."""
    with no_reports() as folder:
        if folder_windows(folder):
            raise AssertionError("A window already shows the reports folder")
        owner, window = launch(exe, env)
        if os.path.lexists(folder):
            raise AssertionError("A launch must not create the reports folder")
        try:
            choose(exe, env, owner, REPORTS)
            wait(folder.is_dir, "the menu to create the reports folder")
            wait(lambda: folder_windows(folder), "a window that shows the reports folder", 60)
        finally:
            folder_windows(folder, close=True)
        wait(lambda: not folder_windows(folder), "the window of the reports folder to close")
        wait(lambda: removed(folder), "the empty reports folder to go")

        folder.touch()
        try:
            choose(exe, env, owner, REPORTS)
            said = wait(lambda: notice(owner), "the reason why the reports folder stays closed")
        finally:
            folder.unlink()
        # ERROR_ALREADY_EXISTS: a file has the folder's name.
        if "reports" not in said or "os error 183" not in said:
            raise AssertionError(f"The message must say why the folder did not open, not {said!r}")
        quiet(exe, env, owner, "after a folder that did not open")
        check_licenses(exe, env, owner)
        close(owner, window)


def check_licenses(exe, env, owner):
    """Open the common texts beside the programs. Explain a missing folder."""
    app = exe.with_name("licenses")
    app.mkdir()
    try:
        choose(exe, env, owner, LICENSES)
        wait(lambda: folder_windows(app), "a window that shows the app licenses", 60)
    finally:
        folder_windows(app, close=True)
        wait(lambda: removed(app), "the check's own licenses folder to go")
    choose(exe, env, owner, LICENSES)
    said = wait(lambda: notice(owner), "the reason why the licenses stay closed")
    if f"{app} is missing." not in said:
        raise AssertionError("The message must say which license folder is missing")
    quiet(exe, env, owner, "after licenses that did not open")


def quiet(exe, env, owner, when):
    if (said := opened(exe, env, owner)) != QUIET:
        raise AssertionError(f"The menu must stay quiet {when}, not say {said}")


def says(exe, env, owner, expected, seconds=20):
    """Wait until the owner's menu has these rows, and no others."""
    deadline = time.monotonic() + seconds
    while (said := opened(exe, env, owner)) != expected:
        if time.monotonic() > deadline:
            raise AssertionError(f"The menu must say {expected}, not {said}")


def explained(exe, env, owner, trouble):
    """Wait until the owner's menu says why games get no answer, and nothing else."""
    says(exe, env, owner, menu_with("Ready", *trouble))


@contextmanager
def another_boubou():
    """Hold the mailbox writer lock as another BouBou would. The app asks Windows where it is and
    ignores LOCALAPPDATA, so this is the user's own lock."""
    folder = Path(os.environ["LOCALAPPDATA"], "boubou")
    folder.mkdir(exist_ok=True)
    with open(folder / "link.lock", "ab") as lock:
        try:
            msvcrt.locking(lock.fileno(), msvcrt.LK_NBLCK, 1)
        except PermissionError as error:
            # Opening the file can fail the same way, so a held lock gets its own error.
            raise BlockingIOError("The mailbox writer lock is held") from error
        try:
            yield
        finally:
            msvcrt.locking(lock.fileno(), msvcrt.LK_UNLCK, 1)


@contextmanager
def paused_game(mailbox):
    """A confirmed, paused client holds the owner without starting a download."""
    load = os.urandom(12).hex()
    frame = {"v": 3, "load": load, "pub": 0, "host": "", "through": 0, "cut": 0,
             "state": {"paused": True}, "records": [], "config": {"game": "com.example", "stt": "whisper-base"}}
    stopped = threading.Event()

    def publish():
        frame["pub"] += 1
        with (mailbox / "to_boubou.txt").open("w", encoding="ascii", newline="\n") as file:
            file.write(json.dumps(frame, separators=(",", ":")) + "\n")

    def received(confirmed=False):
        try:
            reply = json.loads((mailbox / "to_game.json").read_bytes())
        except (OSError, ValueError):
            return None
        if reply["v"] == 3 and reply["load"] == load and (not confirmed or reply["state"]["status"] != "setup"):
            return reply

    def heartbeat():
        while not stopped.is_set():
            publish()
            stopped.wait(0.5)

    publish()
    challenge = wait(received, "a Game Link challenge")
    if not challenge["host"] or challenge["state"]["status"] != "setup":
        raise AssertionError("Expected a Game Link challenge before loading")
    frame["host"] = challenge["host"]
    del frame["config"]
    reports = threading.Thread(target=heartbeat)
    reports.start()
    try:
        reply = wait(lambda: received(confirmed=True), "the host to confirm the paused client")
        state = reply["state"]
        if reply["host"] != frame["host"] or state["status"] not in ("waiting", "paused") or state["ready"]:
            raise AssertionError("A paused game must stay connected without starting models")
        yield
    finally:
        stopped.set()
        reports.join()


def check_troubles(exe, data, env):
    for option, value, reason in (("--game-folder", None, WRONG_OPTIONS),
                                  ("--voice-program", "com.example.reader=Reader.exe", WRONG_PROGRAM)):
        owner, window = launch(exe, env, option, *([value] if value else []))
        explained(exe, env, owner, reason)
        close(owner, window)

    mailbox = data / "private-game"
    mailbox.mkdir()
    with another_boubou():
        owner, window = launch(exe, env, "--game-folder", mailbox)
        explained(exe, env, owner, FAILED)
    choose(exe, env, owner, FAILED[0])
    with paused_game(mailbox):
        try:
            with another_boubou():
                raise AssertionError("The app must hold the mailbox lock while it answers")
        except BlockingIOError:
            pass
        if (data / "BouBou/models/hub").exists():
            raise AssertionError("A paused game downloaded models")
    close(owner, window)


def check_log(data):
    """The app's log tells what the check has caused, in a limited size, and nothing private. The app
    finds the log through LOCALAPPDATA, so a log that this user has is not touched."""
    folder = data / "BouBou/logs"
    parts = {path.name: path.read_bytes() for path in folder.iterdir()}
    # game-link/windows/log.rs
    if not parts.keys() <= {"boubou.log", "boubou.1.log", "boubou.2.log"} \
            or any(len(part) > 256 << 10 for part in parts.values()):
        raise AssertionError(f"The log must keep to its parts and their size, not {parts.keys()}")
    log = b"".join(parts.values()).decode("ascii")
    for event in ("started version=", "quit\n"):
        if event not in log:
            raise AssertionError(f"The log must have {event!r}")
    # Every Windows path has a backslash, and an address has two slashes.
    for private in (*PRIVATE, "\\", "//"):
        if private in log:
            raise AssertionError("The log must not have private details")


def check_activity(menu, client):
    """Hold two real uploads before sending audio. Watch the open menu update in place."""
    @contextmanager
    def pending(query):
        with socket.create_connection(("127.0.0.1", client.port), timeout=5) as sock, \
                client.tls.wrap_socket(sock, server_hostname="127.0.0.1") as stream:
            head = (f"POST /v1/audio/detections{query} HTTP/1.1\r\nHost: 127.0.0.1:{client.port}\r\n"
                    f"Authorization: {client.authorization}\r\nContent-Type: multipart/form-data; boundary=x\r\n"
                    "Content-Length: 1024\r\nExpect: 100-continue\r\n\r\n")
            stream.sendall(head.encode())
            with stream.makefile("rb") as reply:
                if reply.readline() != b"HTTP/1.1 100 Continue\r\n":
                    raise AssertionError("The upload was not admitted")
                yield

    with pending("?app_name=Read%20%26%20Write"):
        with pending(""):
            wait(lambda: rows(menu) == ["BouBou", "Ready", "", "Read & Write", "Local App",
                                        "", "More", "Quit BouBou…"], "both uploads to appear")
        wait(lambda: rows(menu) == ["BouBou", "Ready", "", "Read & Write", "", "More",
                                    "Quit BouBou…"], "only the anonymous upload to leave")
    wait(lambda: rows(menu) == QUIET, "the tray to return to Ready")


def check(exe, data):
    if subsystem(exe) != IMAGE_SUBSYSTEM_WINDOWS_GUI:
        raise AssertionError("The desktop app must not open a console")
    if user32.FindWindowW(CLASS, None):
        raise AssertionError("Another desktop owner is already running")
    # Only debug builds read the second one. It keeps the user's own shared folder out of the check.
    env = dict(os.environ, LOCALAPPDATA=str(data), BOUBOU_TEST_APPS=str(data / "apps"))

    restore(RUN, "BouBou", None)
    restore(OWN, OFFERED, None)
    restore(PROGRAMS, READER, None)
    restore(OWN, PAUSE, None)
    owner, window = launch(exe, env)
    command = value(RUN, "BouBou")
    if command is None or command[1] != winreg.REG_SZ or \
            os.path.normcase(command[0]) != os.path.normcase(f'"{exe}" --background'):
        raise AssertionError(f"The first launch must start this executable with Windows: {command}")
    if value(OWN, OFFERED) != command:
        raise AssertionError("The first launch must remember its exact Start with Windows command")
    # Otherwise Windows reports 96 DPI sizes and stretches the icon.
    awareness = user32.GetAwarenessFromDpiAwarenessContext(user32.GetWindowDpiAwarenessContext(window))
    if awareness != DPI_AWARENESS_SYSTEM_AWARE:
        raise AssertionError(f"The owner must be system DPI aware, not {awareness}")
    if user32.IsWindowVisible(window):
        raise AssertionError("The owner window must stay hidden")
    if not (data / "BouBou/desktop.lock").is_file():
        raise AssertionError("The owner must hold its lock under LOCALAPPDATA")
    wait((data / "BouBou/logs/boubou.log").is_file, "the log")
    wait(lambda: icon(window, NIM_MODIFY), "the notification area icon")
    connection = data / "BouBou/serve/connection.json"
    wait(connection.is_file, "the owner's API connection")
    check_acl(connection)
    record = json.loads(connection.read_bytes())
    if not re.fullmatch("[0-9a-f]{32}", record.pop("listener", "")) or record != {
            "version": 1, "url": "https://127.0.0.1:2682",
            "certificate": api.CERTIFICATE, "key": "key", "default_serve": True}:
        raise AssertionError("Unexpected Desktop connection record")
    client = local_client(data / "BouBou", 2682)
    api.json_response(client, "GET", "/v1/models", 401)
    api.json_response(client, "GET", "/v1/models", 200)
    if (data / "BouBou/models/hub").exists():
        raise AssertionError("Desktop discovery downloaded models")

    # After Explorer restarts, the shell has forgotten the icon until the owner adds it again.
    if not icon(window, NIM_DELETE) or icon(window, NIM_MODIFY):
        raise AssertionError("Could not remove the icon to simulate an Explorer restart")
    taskbar_created = user32.RegisterWindowMessageW("TaskbarCreated")
    user32.PostMessageW(window, taskbar_created, 0, 0)
    wait(lambda: icon(window, NIM_MODIFY), "the icon after Explorer restarted")

    # A second launch for the same user opens the owner's menu, keeps the owner and exits.
    if menu_of(owner.pid):
        raise AssertionError("The menu must stay closed until someone asks for it")
    second = start(exe, env)
    if second.wait(timeout=20) != 0:
        raise AssertionError("A second launch must exit successfully")
    menu = wait(lambda: menu_of(owner.pid), "the menu a second launch opens")
    if (said := rows(menu)) != QUIET:
        raise AssertionError(f"A normal launch must keep its menu quiet, not say {said}")
    check_activity(menu, client)
    # Another launch while the menu is open leaves that menu alone.
    third = start(exe, env)
    if third.wait(timeout=20) != 0:
        raise AssertionError("A launch while the menu is open must exit successfully")
    time.sleep(1)
    if menu_of(owner.pid) != menu:
        raise AssertionError("A launch while the menu is open must keep that menu open")
    dismiss(owner, menu)
    if owner.poll() is not None or user32.FindWindowW(CLASS, None) != window:
        raise AssertionError("A second launch must keep the first owner")
    close(owner, window)

    check_reports(exe, env)
    check_troubles(exe, data, env)

    # The claim ends with the process, so the next launch owns BouBou again. Once the person
    # turned Start with Windows off, a launch leaves it off.
    restore(RUN, "BouBou", None)
    again, window = launch(exe, env, "--background")
    wait(lambda: icon(window, NIM_MODIFY), "the background icon")
    time.sleep(0.5)  # A manual launch would show the menu after discovery.
    if menu_of(again.pid):
        raise AssertionError("Background launch opened a menu")
    if value(RUN, "BouBou") is not None:
        raise AssertionError("A later launch must not turn Start with Windows back on")
    close(again, window)
    check_log(data)


def main():
    exe = Path(sys.argv[1]).resolve()
    saved = value(RUN, "BouBou"), value(OWN, OFFERED), value(PROGRAMS, READER), \
        value(OWN, PAUSE)
    try:
        with TemporaryDirectory(ignore_cleanup_errors=True) as data:
            try:
                check(exe, Path(data))
            finally:
                end_launched()
    finally:
        restore(RUN, "BouBou", saved[0])
        restore(OWN, OFFERED, saved[1])
        restore(PROGRAMS, READER, saved[2])
        restore(OWN, PAUSE, saved[3])
    print("The tray, protected API, paused mailbox, owner retry and process shutdown passed.")


if __name__ == "__main__":
    main()
