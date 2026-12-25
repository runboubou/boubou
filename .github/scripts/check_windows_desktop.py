"""Run the Windows desktop owner: one per user, no console, one icon that survives an Explorer
restart, Start with Windows on only at the first launch, a second launch that opens its menu, and
it quits when asked. Action assistance stays off once it is turned off. The menu opens the folder for
reports and the license texts, or says why it can't. When games get no answer, the menu says why and
can try again. With a stand-in runner, the menu says how far a game is, a runner that fails can be replaced, a game that asks
for action assistance gets it once its files are verified, apps in the shared folder link one after
the other, and the menu approves a program for voice in one of them. The menu and `boubou run`, whose
executable is beside this one, both name a model that stopped. An app that knows a release downloads
it from a server on this machine, but only once a game asks and for a PC that can run it, and then
links that game.
Its setup window opens for a person but not with Windows, names the graphics card, turns Start with
Windows on and off, pauses, resumes and hides without stopping the download, and goes away once BouBou
is ready. Later, the menu opens it to show which app is connected. Its log tells of all this without
anything private."""

import ctypes
import hashlib
import json
import msvcrt
import os
import re
import struct
import subprocess
import sys
import threading
import time
import winreg
from contextlib import ExitStack, contextmanager
from ctypes import wintypes
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from tempfile import TemporaryDirectory

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "packaging/qwen/windows"))
from build_archive import write_archive
from check_windows_runner import stage
from test_archive import FILES

CLASS = "BouBou.Desktop"
RUN = r"Software\Microsoft\Windows\CurrentVersion\Run"
OWN = r"Software\BouBou"
OFFERED = "StartWithWindowsOffered"
ASSISTANCE = "ActionAssistance"
PAUSE = "SetupPaused"
PROGRAMS = OWN + r"\VoicePrograms"
READER = "com.example.reader"
# Of what the games in this check say about themselves, the player and each turn.
PRIVATE = ["com.example", "zomboid", "Zomboid", "Mara", "save-1", "Speak briefly", "Before", "After.",
           "Between", "Fail now", "Lose the model", "First.", "Again.", "Mine.", "Assisted.", "Hello.",
           "private", "Someone"]
WM_GETTEXT = 0x000D
WM_CLOSE = 0x0010
WM_COMMAND = 0x0111
WM_KEYDOWN = 0x0100
MN_GETHMENU = 0x01E1
VK_RETURN = 0x0D
VK_ESCAPE = 0x1B
VK_DOWN = 0x28
MENU_CLASS = "#32768"
# desktop/windows/tray.rs
ICON_EVENT = 0x8001
WM_CONTEXTMENU = 0x007B
# desktop/windows/window.rs
SETUP_CLASS = "BouBou.Setup"
HEADING, DETAIL, AMOUNT, BAR, ACTION, BACKGROUND = 101, 102, 103, 104, 105, 2
DEVICE, PERCENT, STARTUP = 106, 107, 108
BM_GETCHECK = 0x00F0
BM_CLICK = 0x00F5
DIALOG_CLASS = "#32770"
MF_GRAYED = 0x0001
MF_CHECKED = 0x0008
MF_HILITE = 0x0080
MF_BYPOSITION = 0x0400
IMAGE_SUBSYSTEM_WINDOWS_GUI = 2

REPORTS, LICENSES = "Open reports folder", "Licenses"
SETUP, STATUS = "Show setup", "Show status"


def menu_with(name, *said, show=STATUS):
    """The rows of a menu that says this. The rows below never change their order."""
    return [name, *said, "", show, "Start with Windows", "Action assistance", "", REPORTS, LICENSES, "",
            "Quit BouBou"]


# A hosted runner has no sound output, and the menu then says so for a connected game.
SILENT = [] if ctypes.WinDLL("winmm").waveOutGetNumDevs() else [
    "BouBou cannot open a sound output.", "Check your speakers or headset. Typing goes on."]
QUIET = menu_with("BouBou")
# The only model set that the app has.
MODELS = "pocket-tts:english_2026-10"
PREPARING = menu_with("BouBou\tPreparing")
CONNECTED = menu_with("BouBou\tConnected", *SILENT)
PAUSED = menu_with("BouBou\tPaused", "Your progress is saved.", "Resume", show=SETUP)
TESTING = menu_with("BouBou\tTesting", "Pause", show=SETUP)
STANDBY = menu_with("BouBou\tStandby", show=SETUP)
READY = menu_with("BouBou\tReady")
WRONG_OPTIONS = ["Some start options are missing or wrong.",
                 "Use --runner, --index and --index-sha256 together."]
WRONG_PROGRAM = ["BouBou cannot use a program given for voice.",
                 "Use --voice-program <APP ID>=<PATH TO EXE>, once per app."]
OCCUPIED = ["Another BouBou is answering games.", "Quit the other copy, then try again.",
            "Try again"]
WRONG_FILES = ["BouBou could not verify its runner files.", "Reinstall them, then try again.",
               "Try again"]
NO_CARD = ["BouBou found no NVIDIA graphics card.",
           "If you have one, install its driver, then try again.", "Try again"]
OLD_DRIVER = ["The NVIDIA driver is too old.", "Install version 616.92 or later, then try again.",
              "Try again"]
DAMAGED = ["BouBou's files need repair.", "Repair downloads only what is damaged.", "Repair"]
CHAT_ONLY = menu_with("BouBou\tConnected", *SILENT, "Chat only. BouBou could not get its action files.",
                      "Check your internet connection, then try again.", "Try again")
FAILED = ["BouBou stopped answering games.", "Try again, or quit BouBou and start it again.",
          "Try again"]
MODEL_STOPPED = ["The local model stopped.", FAILED[1], "Try again"]

user32 = ctypes.WinDLL("user32", use_last_error=True)
user32.FindWindowW.argtypes = [wintypes.LPCWSTR, wintypes.LPCWSTR]
user32.FindWindowW.restype = wintypes.HWND
user32.FindWindowExW.argtypes = [wintypes.HWND, wintypes.HWND, wintypes.LPCWSTR, wintypes.LPCWSTR]
user32.FindWindowExW.restype = wintypes.HWND
user32.PostMessageW.argtypes = [wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM]
user32.PostMessageW.restype = wintypes.BOOL
user32.SendMessageW.argtypes = [wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM]
user32.SendMessageW.restype = wintypes.HMENU
user32.GetMenuItemCount.argtypes = [wintypes.HMENU]
user32.GetMenuItemCount.restype = ctypes.c_int
user32.GetMenuStringW.argtypes = [wintypes.HMENU, wintypes.UINT, wintypes.LPWSTR, ctypes.c_int,
                                  wintypes.UINT]
user32.GetMenuStringW.restype = ctypes.c_int
user32.GetMenuState.argtypes = [wintypes.HMENU, wintypes.UINT, wintypes.UINT]
user32.GetMenuState.restype = wintypes.UINT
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
DPI_AWARENESS_PER_MONITOR_AWARE = 2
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
    return owner, wait(lambda: user32.FindWindowW(CLASS, None), "the owner window")


def close(owner, window):
    if not user32.PostMessageW(window, WM_CLOSE, 0, 0):
        raise ctypes.WinError(ctypes.get_last_error())
    if owner.wait(timeout=20) != 0:
        raise AssertionError("The owner must exit successfully when closed")
    out, err = owner.communicate()
    if out or err:
        raise AssertionError("The owner must not write to standard output or error")


def rows(menu):
    """The text of each row of an open menu. A separator has none."""
    handle = user32.SendMessageW(menu, MN_GETHMENU, 0, 0)
    texts = []
    for position in range(user32.GetMenuItemCount(handle)):
        text = ctypes.create_unicode_buffer(256)
        user32.GetMenuStringW(handle, position, text, len(text), MF_BYPOSITION)
        texts.append(text.value)
    return texts


def highlighted(menu):
    """The position of the row that Enter would choose, if any."""
    handle = user32.SendMessageW(menu, MN_GETHMENU, 0, 0)
    for position in range(user32.GetMenuItemCount(handle)):
        if user32.GetMenuState(handle, position, MF_BYPOSITION) & MF_HILITE:
            return position
    return None


def press(menu, key, done, what):
    user32.PostMessageW(menu, WM_KEYDOWN, key, 0)
    wait(done, what)


def dismiss(owner, menu):
    press(menu, VK_ESCAPE, lambda: not menu_of(owner.pid), "Escape to dismiss the menu")


def open_menu(exe, env, owner):
    """Open the owner's menu with a second launch, or at its icon if it prepares a runner, because a
    second launch then shows an unfinished setup."""
    if menu_of(owner.pid):
        raise AssertionError("The menu must stay closed until someone asks for it")
    if "BOUBOU_TEST_RELEASE" in env:
        user32.PostMessageW(user32.FindWindowW(CLASS, None), ICON_EVENT, 0, WM_CONTEXTMENU)
    elif start(exe, env).wait(timeout=20) != 0:
        raise AssertionError("A second launch must exit successfully")
    return wait(lambda: menu_of(owner.pid), "the menu")


def opened(exe, env, owner):
    """What the owner's menu says."""
    menu = open_menu(exe, env, owner)
    said = rows(menu)
    dismiss(owner, menu)
    return said


def choose(exe, env, owner, row, game=None):
    """Choose `row` as the keyboard does: Down until it is highlighted, then Enter. A running
    `game` reports right before Enter, as a real one does every second, so the next attempt finds
    its status fresh however long the menu took."""
    menu = open_menu(exe, env, owner)
    said = rows(menu)
    for _ in said:
        if (at := highlighted(menu)) == said.index(row):
            if game:
                game.play()
            press(menu, VK_RETURN, lambda: not menu_of(owner.pid), f"Enter to choose {row}")
            return
        press(menu, VK_DOWN, lambda: highlighted(menu) != at, "Down to move the highlight")
    raise AssertionError(f"Down must reach {row} in {said}")


def try_again(exe, env, owner, game=None):
    choose(exe, env, owner, "Try again", game)


def assisted(exe, env, owner):
    """Whether the menu shows that action assistance is on."""
    menu = open_menu(exe, env, owner)
    handle = user32.SendMessageW(menu, MN_GETHMENU, 0, 0)
    at = rows(menu).index("Action assistance")
    checked = bool(user32.GetMenuState(handle, at, MF_BYPOSITION) & MF_CHECKED)
    dismiss(owner, menu)
    return checked


def voice_switch(exe, env, owner):
    """The menu's row for voice, whether it is checked and whether nobody can choose it."""
    menu = open_menu(exe, env, owner)
    handle = user32.SendMessageW(menu, MN_GETHMENU, 0, 0)
    found = None
    for at, text in enumerate(rows(menu)):
        if text.startswith("Voice in "):
            state = user32.GetMenuState(handle, at, MF_BYPOSITION)
            found = text, bool(state & MF_CHECKED), bool(state & MF_GRAYED)
    dismiss(owner, menu)
    return found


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


def setup_window():
    """The setup window, if it is visible."""
    window = user32.FindWindowW(SETUP_CLASS, None)
    return window if window and user32.IsWindowVisible(window) else None


def page(control):
    """The text of a visible control in the setup window, or nothing."""
    window = setup_window()
    item = window and user32.GetDlgItem(window, control)
    if not item or not user32.IsWindowVisible(item):
        return None
    text = ctypes.create_unicode_buffer(512)
    user32.SendMessageW(item, WM_GETTEXT, len(text), ctypes.addressof(text))
    return text.value


def shows(heading, action, seconds=20):
    """Wait until the setup window has this heading and this button."""
    wait(lambda: (page(HEADING), page(ACTION)) == (heading, action),
         f"the setup window to say {heading!r} and offer {action!r}", seconds)


def click(control):
    user32.PostMessageW(user32.GetDlgItem(setup_window(), control), BM_CLICK, 0, 0)


def check_startup(exe, env, owner):
    """The box in the window and the row in the menu are one setting."""
    def checked():
        box = user32.GetDlgItem(setup_window(), STARTUP)
        return bool(user32.SendMessageW(box, BM_GETCHECK, 0, 0))

    command = value(RUN, "BouBou")
    if command is None or not checked():
        raise AssertionError("Start with Windows must be on after the first launch")
    click(STARTUP)
    wait(lambda: value(RUN, "BouBou") is None and not checked(), "the box to turn Start with Windows off")
    choose(exe, env, owner, "Start with Windows")
    wait(lambda: value(RUN, "BouBou") == command and checked(), "the menu to turn it on in both")


def show_setup(exe, env, owner):
    """A second launch shows the window of an unfinished setup, and no menu."""
    if start(exe, env).wait(timeout=20) != 0:
        raise AssertionError("A second launch must exit successfully")
    wait(setup_window, "the setup window a second launch shows")
    if menu_of(owner.pid):
        raise AssertionError("A second launch must not open the menu over the setup window")


def check_assistance(exe, env):
    """Action assistance is on until the person turns it off, also after another launch."""
    owner, window = launch(exe, env)
    if not assisted(exe, env, owner) or value(OWN, ASSISTANCE) is not None:
        raise AssertionError("Action assistance must be on before anyone chooses")
    for on in (False, True, False):
        choose(exe, env, owner, "Action assistance")
        if assisted(exe, env, owner) != on or value(OWN, ASSISTANCE) != (on, winreg.REG_DWORD):
            raise AssertionError(f"Action assistance must remember {on=}")
    close(owner, window)
    owner, window = launch(exe, env)
    if assisted(exe, env, owner):
        raise AssertionError("A later launch must not turn action assistance back on")
    close(owner, window)
    restore(OWN, ASSISTANCE, None)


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


def check_licenses(exe, env, owner, runner=None):
    """The menu opens the texts beside the app, and those of an installed runner. Without the app's,
    as in a build that no package holds, it says so."""
    app = exe.with_name("licenses")
    if os.path.lexists(app):
        raise AssertionError(f"This check needs the name {app}")
    folders = [app] if runner is None else [app, runner / "py/licenses"]
    app.mkdir()
    try:
        choose(exe, env, owner, LICENSES)
        for folder in folders:
            wait(lambda: folder_windows(folder), f"a window that shows {folder}", 60)
    finally:
        for folder in folders:
            folder_windows(folder, close=True)
        wait(lambda: removed(app), "the check's own licenses folder to go")
    if runner is None:
        choose(exe, env, owner, LICENSES)
        said = wait(lambda: notice(owner), "the reason why the licenses stay closed")
        if f"{app} is missing." not in said:
            raise AssertionError(f"The message must say which folder is missing, not {said!r}")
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


def explained(exe, env, owner, trouble, show=STATUS):
    """Wait until the owner's menu says why games get no answer, and nothing else."""
    says(exe, env, owner, menu_with("BouBou\tNeeds attention", *trouble, show=show))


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


class Game:
    """A game in one epoch of its mailbox."""

    def __init__(self, mailbox, epoch, game="example", version=1, **asks):
        """Say hello, and wait until BouBou answers."""
        self.mailbox, self.epoch, self.said, self.turns = mailbox, epoch, 0, 0
        self.version = version
        self.saying, self.read = threading.Lock(), []
        (mailbox / "to_boubou.txt").write_bytes(b"")
        self.say(t="hello", game=game, game_version="1", mod_version="1", save="save-1",
                 name="Mara", instructions="Speak briefly.", tools=[], voices={},
                 fallback={"no_answer": ["What?"], "refused": ["No."]}, **asks)
        self.boot = wait(self.answer, "BouBou to answer the game")

    def say(self, **message):
        with self.saying:  # A game that is `playing` reports on a thread of its own.
            self.said += 1
            line = json.dumps({"v": self.version, "e": self.epoch, "s": self.said, **message}) + "\n"
            with open(self.mailbox / "to_boubou.txt", "a", encoding="utf-8", newline="\n") as lines:
                lines.write(line)

    def play(self, ack=0):
        """Report a running game, which is when BouBou starts its runner."""
        self.say(t="status", ack=ack, gen=self.turns, paused=False, state={}, offered=[])

    @contextmanager
    def playing(self):
        """Report twice a second until the game stops, and confirm what BouBou has said."""
        stop = threading.Event()

        def report():
            while not stop.wait(0.5):
                # BouBou removes what is confirmed, so keep it first.
                self.read += self.mail()
                self.play(max((message["s"] for message in self.read), default=0))

        reports = threading.Thread(target=report)
        reports.start()
        try:
            yield self
        finally:
            stop.set()
            reports.join()

    def type(self, words):
        """Take a turn, and return its name."""
        turn = self.turns + 1
        self.say(t="turn", id=f"g{turn}", gen=turn, input=words, state={}, offered=[])
        self.turns = turn  # Only now: BouBou ignores a turn after a status that counts it.
        return f"g{turn}"

    def reply(self, turn):
        """The reply to a turn, once BouBou has said that it is complete."""
        said = (message for message in self.read if message["t"] == "say" and message["final"])
        return next((message["text"] for message in said if message["turn"] == turn), None)

    def welcome(self):
        """The newest welcome."""
        welcomes = [message for message in [*self.read, *self.mail()] if message["t"] == "welcome"]
        return max(welcomes, key=lambda message: message["s"], default={})

    def assistance(self):
        """What the newest welcome says about action assistance."""
        return self.welcome().get("decision_model")

    def mail(self):
        """What BouBou says in this epoch."""
        try:
            messages = json.loads((self.mailbox / "to_game.json").read_bytes())
        except (OSError, ValueError):
            return []  # Missing, or being replaced.
        return [message for message in messages if message["e"] == self.epoch]

    def answer(self):
        """The boot of the BouBou that welcomes this epoch, if one does."""
        return next((message["b"] for message in self.mail() if message["t"] == "welcome"), None)

    def welcomed_again(self):
        """Whether a new boot of BouBou welcomes this epoch too."""
        boot = self.answer()
        return bool(boot) and boot != self.boot


def start_over(exe, env, owner, game, epoch):
    """Try again, and let the game start the new epoch that the next attempt asks for."""
    # The game goes on in its old epoch until then.
    game.play()
    try_again(exe, env, owner, game)
    # BouBou withdraws this welcome after five seconds, so look for it first.
    wait(game.welcomed_again, "the next attempt to welcome the game again")
    game.play()
    quiet(exe, env, owner, "until the game starts over")
    game = Game(game.mailbox, epoch)
    game.play()
    return game


def check_troubles(exe, data, env):
    """What keeps games unanswered shows in the menu, which can try again and still quits."""
    owner, window = launch(exe, env, "--runner", data / "private")
    explained(exe, env, owner, WRONG_OPTIONS)
    close(owner, window)

    runner, pair, game = data / "private", data / "private-pair", data / "private-game"
    for name, content in FILES.items():
        path = runner / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(content)
    write_archive(runner, pair)
    index = pair / "index.json"
    matching = index.read_bytes()
    index.write_text("{}")
    owner, window = launch(exe, env, "--runner", runner, "--index", index, "--index-sha256", "0" * 64,
                           "--voice-program", "com.example.reader=Reader.exe")
    explained(exe, env, owner, WRONG_PROGRAM)
    close(owner, window)
    mailbox = game / "Lua/Someone"
    mailbox.mkdir(parents=True)
    options = ["--runner", runner, "--index", index, "--game-folder", game, "--index-sha256"]
    # CI has no NVIDIA card. Only debug builds read this driver version of a stand-in card.
    driver = data / "driver"
    driver.write_text("61692")
    carded = dict(env, BOUBOU_TEST_CARD=str(driver))
    with another_boubou():
        owner, window = launch(exe, carded, *options, "malformed")
        explained(exe, env, owner, OCCUPIED)
    # With the other copy gone, another attempt takes the lock and answers games.
    try_again(exe, env, owner)
    Game(mailbox, "k3h9x0qa")
    try:
        with another_boubou():
            raise AssertionError("The app must hold the mailbox writer lock while it answers")
    except BlockingIOError:
        pass
    quiet(exe, env, owner, "after a retry that works")
    # A malformed digest says nothing about the files, so the menu blames none.
    Game(mailbox, "q7c5n2vd").play()
    explained(exe, env, owner, FAILED)
    close(owner, window)

    # The app looks at the PC and its runner only for a game, so both stay quiet until then. The
    # files are wrong too, but a PC without a card never reads them.
    options.append(hashlib.sha256(matching).hexdigest())
    owner, window = launch(exe, env, *options)
    quiet(exe, env, owner, "until a game connects")
    Game(mailbox, "m4j0y1rb").play()
    explained(exe, env, owner, NO_CARD)
    close(owner, window)

    # The same goes for an old driver. Once that is corrected, the files come next.
    driver.write_text("61691")
    owner, window = launch(exe, carded, *options)
    game = Game(mailbox, "p8d2w6mf")
    game.play()
    explained(exe, env, owner, OLD_DRIVER)
    driver.write_text("61692")
    game = start_over(exe, env, owner, game, "h2s9r4gc")
    explained(exe, env, owner, WRONG_FILES)
    index.write_bytes(matching)
    start_over(exe, env, owner, game, "x5b7f0zt")
    # The files pass now, but nothing in them can run.
    explained(exe, env, owner, FAILED)
    close(owner, window)


def answered(game, words, heard=None):
    """The stand-in replies with all that it has heard since it started."""
    heard = heard or words
    turn = game.type(words)
    if (said := wait(lambda: game.reply(turn), f"the reply to {words!r}")) != heard:
        raise AssertionError(f"The runner must have heard only {heard!r}, not {said!r}")


def check_games(exe, data, env):
    """The menu says how far a game is, and Try again replaces a runner that failed in a turn."""
    # These games use the given folder itself. In `check_troubles`, they use a path below it.
    work, mailbox = data / "stand-in", data / "mailbox"
    work.mkdir()
    pin = stage(work, Path(__file__).with_name("stand_in_realtime.py"))
    mailbox.mkdir()
    files = {"model.bin": b"decide", "NOTICE": b"notice"}
    (work / "decision.json").write_text(json.dumps({"revision": "test", "files": [
        {"path": name, "size": len(content), "sha256": hashlib.sha256(content).hexdigest()}
        for name, content in files.items()]}), encoding="utf-8")
    # Only debug builds read these. CI has no NVIDIA card and downloads no real decision files.
    env = dict(env, BOUBOU_TEST_CARD=str(data / "driver"),
               BOUBOU_TEST_DECISION=str(work / "decision.json"))
    options = ["--runner", work / "Moved 语音", "--index-sha256", pin,
               "--index", work / "pair/index.json"]
    owner, window = launch(exe, env, *options, "--game-folder", mailbox)

    with Game(mailbox, "c2v8s4ke").playing() as game:
        says(exe, env, owner, PREPARING)
        (work / "loaded").touch()
        says(exe, env, owner, CONNECTED)
        answered(game, "Before.")
        if game.welcome().get("voice") is not False:
            raise AssertionError("The welcome of this game must say voice: false")
        # The runner stops in the middle of this turn.
        game.type("Fail now.")
        explained(exe, env, owner, FAILED)
        game.type("Between.")
        try_again(exe, env, owner)
        wait(game.welcomed_again, "the next attempt to welcome the game again")
        # The old conversation goes on, but nothing in it starts a runner or is said again.
        reported = game.said
        wait(lambda: game.said > reported + 1, "the game to report again")
        quiet(exe, env, owner, "until the game starts over")

    with Game(mailbox, "e6y3u0lp").playing() as game:
        says(exe, env, owner, CONNECTED)
        answered(game, "Before the model stops.")
        game.type("Lose the model.")
        explained(exe, env, owner, MODEL_STOPPED)
        try_again(exe, env, owner)
        wait(game.welcomed_again, "the next attempt to welcome the game again")

    with Game(mailbox, "t6z1b9hu", "projectzomboid").playing() as game:
        # More rows follow if voice does not work on this machine.
        wait(lambda: f"{STATUS}\tProject Zomboid" in opened(exe, env, owner), "the name of the game in the menu")
        answered(game, "After.")
    # The game has stopped. Its runner stops only when it may, but the menu does not wait for it.
    says(exe, env, owner, QUIET)
    (work / "stopped").touch()

    # No game has asked for assistance, so BouBou has prepared nothing. With the decision files in
    # place, a game that asks gets it. The switch takes it away and brings it back in the same
    # conversation.
    decision = data / "BouBou/decision/test"
    if decision.parent.exists():
        raise AssertionError("BouBou prepared decision files that no game asked for")
    decision.mkdir(parents=True)
    for name, content in {**files, "desktop.ini": b"from Explorer"}.items():
        (decision / name).write_bytes(content)
    with Game(mailbox, "r5f1g8xe", version=2, decision_model="enabled").playing() as game:
        wait(lambda: game.assistance() == "enabled", "action assistance")

        def switch(state):
            choose(exe, env, owner, "Action assistance")
            wait(lambda: game.assistance() == state, f"action assistance to be {state}")

        switch("unavailable")
        switch("enabled")
        says(exe, env, owner, CONNECTED)
        # A file in place of the folder fails without a download. Then the person tries again.
        switch("unavailable")
        decision.rename(data / "aside")
        decision.touch()
        choose(exe, env, owner, "Action assistance")
        says(exe, env, owner, CHAT_ONLY)
        decision.unlink()
        (data / "aside").rename(decision)
        try_again(exe, env, owner)
        wait(lambda: game.assistance() == "enabled", "action assistance after another try")
        says(exe, env, owner, CONNECTED)
        answered(game, "Assisted.")
    says(exe, env, owner, QUIET)

    # Quit works while a runner loads.
    (work / "loaded").unlink()
    (work / "loading").unlink()
    with Game(mailbox, "w3d7n5ya").playing():
        says(exe, env, owner, PREPARING)
        wait((work / "loading").exists, "the next runner to load")
        close(owner, window)

    (work / "loaded").touch()
    check_console(exe.with_name("boubou.exe"), env, work / "Moved 语音", work / "pair/index.json", pin)
    check_shared_folder(exe, data / "apps", env, options)


def check_console(exe, env, runner, index, pin):
    """`boubou run` names a model that stopped in the middle of a typed turn, although it hears of
    an error first."""
    result = subprocess.run([exe, "run", runner, index, "--index-sha256", pin], env=env, timeout=60,
                            input=b"Report an error and lose the model.\n", capture_output=True)
    last = result.stderr.splitlines()[-1:]
    if result.returncode != 1 or last != [b"boubou: The local model stopped. Start BouBou again."]:
        raise AssertionError(f"The console must name the stopped model, not say {last}")


def check_shared_folder(exe, apps, env, options):
    """An app that makes its folder while BouBou runs links, and another one waits for it."""
    # This approves nothing for the second app below, and the first does not ask for voice.
    owner, window = launch(exe, env, *options, "--voice-program", f"{READER}={exe}")
    quiet(exe, env, owner, "without a shared folder")

    def connected(app_id, *voice):
        show = f"{STATUS}\t{app_id}"
        menu = menu_with("BouBou\tConnected", *SILENT, show=show)
        says(exe, env, owner, [*menu[:-5], *voice, *menu[-5:]])
        choose(exe, env, owner, show)
        shows("Connected", None)
        if (said := (page(DETAIL), page(BACKGROUND))) != (app_id, "Close"):
            raise AssertionError(f"The status must name {app_id}, not say {said}")
        click(BACKGROUND)
        wait(lambda: not setup_window(), "Close to hide the status")

    def app(app_id, epoch, **asks):
        (apps / app_id).mkdir(parents=True, exist_ok=True)
        return Game(apps / app_id, epoch, app_id, **asks)

    with ExitStack() as reading:
        reader = reading.enter_context(app(READER, "a4n7x2be").playing())
        connected(READER)
        answered(reader, "First.")
        # The ID is that of a game that BouBou knows, but here any app can take it.
        with app("projectzomboid", "h9s3q6mz", version=2, talk_key=True).playing() as second:
            wait(lambda: second.welcome().get("error", {}).get("fix") == "BouBou is in use.",
                 "BouBou to tell the second app that it is in use")
            answered(reader, "Again.", "First. Again.")
            reading.close()
            wait(lambda: second.welcome().get("text"), "the second app to link")
            connected("projectzomboid", "Voice in projectzomboid…")
            answered(second, "Mine.")
            if second.welcome().get("voice") is not False:
                raise AssertionError("An app in the shared folder must not get voice")
    says(exe, env, owner, QUIET)
    close(owner, window)
    check_voice_switch(exe, app, env, options, apps.parent / "choice")


def check_voice_switch(exe, app, env, options, answer):
    """The person approves a program for one app in the menu, and withdraws that again. `answer`
    stands for the file dialog, which stays open until this file names the program. Only debug builds
    read it. A real app in front, a microphone and the dialog itself need a real PC."""
    env = dict(env, BOUBOU_TEST_PROGRAM=str(answer))
    row = f"Voice in {READER}"
    ask, on = (row + "…", False, False), (row, True, False)

    def pick(program):
        written = answer.with_name("choice.new")
        written.write_text(str(program), encoding="utf-8")
        written.replace(answer)

    def switched(expected):
        wait(lambda: voice_switch(exe, env, owner) == expected, f"the row {expected}")

    def approved():
        stored = value(PROGRAMS, READER)
        if stored is None:
            return False
        path, kind = stored
        path = os.path.normcase(path.removeprefix("\\\\?\\"))
        if kind != winreg.REG_SZ or path != os.path.normcase(exe):
            raise AssertionError(f"The approval must be the path of the chosen program, not {stored}")
        return True

    owner, window = launch(exe, env, *options)
    with ExitStack() as reading:
        reader = reading.enter_context(app(READER, "b7k2m9wd", version=2, talk_key=True).playing())
        switched(ask)
        choose(exe, env, owner, ask[0])
        # The menu still works, with one dialog at a time.
        switched((ask[0], False, True))
        pick("")
        switched(ask)
        choose(exe, env, owner, ask[0])
        pick(Path(os.environ["SystemRoot"], "explorer.exe"))
        if "Windows folder" not in (said := wait(lambda: notice(owner), "the reason")):
            raise AssertionError(f"The reason must name the rule, not say {said!r}")
        switched(ask)
        if value(PROGRAMS, READER) is not None:
            raise AssertionError("Cancel and a refused program must approve nothing")

        choose(exe, env, owner, ask[0])
        pick(exe)
        switched(on)
        if not approved():
            raise AssertionError("BouBou must remember the approval")
        # BouBou itself is the program here, and it is in front while its menu is open. That needs
        # an interactive desktop and Windows' permission to use a microphone, so it is only reported.
        for _ in range(3):
            opened(exe, env, owner)
        print("With its program in front, the app got voice in the same conversation:",
              reader.welcome().get("voice"))
        choose(exe, env, owner, on[0])
        switched(ask)
        wait(lambda: reader.welcome().get("voice") is False, "the app to hear that voice is off")
        if value(PROGRAMS, READER) is not None or reader.welcome().get("b") != reader.boot:
            raise AssertionError("BouBou must forget the approval in the same conversation")

        # Another app connects while the dialog is open. The choice is still for the first one.
        choose(exe, env, owner, ask[0])
        with app("projectzomboid", "n5r8t3yc", version=2, talk_key=True).playing() as second:
            reading.close()
            other = "Voice in projectzomboid…"
            switched((other, False, True))
            pick(exe)
            wait(approved, "the approval")
            switched((other, False, False))
            if value(PROGRAMS, "projectzomboid") is not None or second.welcome().get("voice"):
                raise AssertionError("An app that connects during the dialog must get no approval")
            # Quit works while the dialog is open.
            choose(exe, env, owner, other)
            close(owner, window)

    for given, expected in ([], on), (["--voice-program", f"{READER}={exe}"], (row, True, True)):
        owner, window = launch(exe, env, *options, *given)
        epoch = "x4c6v1zq" if given else "s2d9f7ge"
        with app(READER, epoch, version=2, talk_key=True).playing():
            switched(expected)
            close(owner, window)


class Site:
    """A server with a runner archive and its index. It keeps every request."""

    def __init__(self, pair):
        self.files = {f"/{name}": (pair / name).read_bytes() for name in ("runner.tar.gz", "index.json")}
        self.asked, self.sent, self.slow = [], 0, threading.Event()
        site = self

        class Handler(BaseHTTPRequestHandler):
            def do_GET(self):
                site.answer(self)

            def log_message(self, *_):
                pass

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.address = f"http://127.0.0.1:{self.server.server_port}"

    def __enter__(self):
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        return self

    def __exit__(self, *_):
        self.server.shutdown()
        self.server.server_close()

    def answer(self, request):
        asked = request.headers.get("Range")
        self.asked.append((request.path, asked))
        body = self.files[request.path]
        size = len(body)
        request.send_response(206 if asked else 200)
        if asked:
            first, last = map(int, asked.removeprefix("bytes=").split("-"))
            body = body[first:last + 1]
            request.send_header("Content-Range", f"bytes {first}-{last}/{size}")
        request.send_header("ETag", '"release"')
        request.send_header("Content-Length", str(len(body)))
        request.end_headers()
        step = 8 << 10
        try:
            for start in range(0, len(body), step):
                if self.slow.is_set():
                    time.sleep(0.2)
                request.wfile.write(body[start:start + step])
                self.sent += step
        except OSError:
            pass  # The app left, as when it is paused.

    def release(self, pin):
        """What a build knows about this release, for BOUBOU_TEST_RELEASE."""
        size = len(self.files["/index.json"])
        return f"{self.address}/runner.tar.gz\n{self.address}/index.json\n{size}\n{pin}\n"


def check_setup(exe, data, env, pair):
    """An ordinary launch of an app that knows a release prepares it, and then links the game."""
    pin = hashlib.sha256((pair / "index.json").read_bytes()).hexdigest()
    folder, driver, release = data / "BouBou/runner" / pin[:16], data / "driver", data / "release"
    app = "com.example.setup"
    mailbox = data / "apps" / app
    mailbox.mkdir(parents=True)
    # Only debug builds read the release and the card.
    env = dict(env, BOUBOU_TEST_RELEASE=str(release))
    carded = dict(env, BOUBOU_TEST_CARD=str(driver))

    def told(game, words):
        wait(lambda: words in game.welcome().get("error", {}).get("fix", ""), f"BouBou to say {words}")

    def asks(site):
        """Wait until the archive is on its way, and return its newest request."""
        before = site.sent
        wait(lambda: site.sent > before + (128 << 10), "the download", 60)
        if (said := opened(exe, env, owner))[0] != "BouBou\tPreparing" or "Pause" not in said \
                or not said[1].startswith("Downloading: "):
            raise AssertionError(f"The menu must say how far the download is, not {said}")
        return site.asked[-1]

    def goes_on(site, how):
        wait(lambda: not setup_window(), f"{how} to hide the setup window")
        before = site.sent
        wait(lambda: site.sent > before + (32 << 10), f"the download after {how}")
        if owner.poll() is not None:
            raise AssertionError(f"{how} must not quit BouBou")

    with Site(pair) as site:
        release.write_text(site.release(pin))
        owner, window = launch(exe, env)
        shows("Needs attention", "Try again")
        if page(DETAIL) != "\n".join(NO_CARD[:2]) or page(BAR) is not None or page(DEVICE):
            raise AssertionError(f"The window must say what the menu says, not {page(DETAIL)}")
        awareness = user32.GetAwarenessFromDpiAwarenessContext(
            user32.GetWindowDpiAwarenessContext(setup_window()))
        if awareness != DPI_AWARENESS_PER_MONITOR_AWARE:
            raise AssertionError(f"The setup window must follow its monitor, not {awareness}")
        explained(exe, env, owner, NO_CARD, SETUP)
        close(owner, window)
        if user32.FindWindowW(SETUP_CLASS, None):
            raise AssertionError("Quit must close the setup window")

        # Start with Windows opens nothing, also if BouBou already runs. The person can.
        owner, window = launch(exe, env, "--background")
        explained(exe, env, owner, NO_CARD, SETUP)
        if start(exe, env, "--background").wait(timeout=20) != 0:
            raise AssertionError("A second launch must exit successfully")
        time.sleep(1)
        if setup_window() or menu_of(owner.pid):
            raise AssertionError("A background launch must open nothing")
        choose(exe, env, owner, SETUP)
        shows("Needs attention", "Try again")
        user32.PostMessageW(setup_window(), WM_KEYDOWN, VK_ESCAPE, 0)
        wait(lambda: not setup_window(), "Escape to hide the setup window")
        show_setup(exe, env, owner)
        close(owner, window)

        # No game has asked for BouBou yet, so a PC that can run it downloads nothing either. Nor does
        # it for a game that works with other models only.
        driver.write_text("61692")
        owner, window = launch(exe, carded)
        shows("BouBou is installed.", None)
        with Game(mailbox, "p4w7e2rt", app, version=2, profiles=["future:1b"]).playing() as game:
            wait(lambda: game.welcome().get("error", {}).get("code") == "unsupported_model", "the refusal")
            time.sleep(1)
        says(exe, env, owner, STANDBY)
        if site.asked or folder.parent.exists():
            raise AssertionError(f"Without a game to serve, BouBou must ask for nothing, not {site.asked}")
        close(owner, window)

        driver.write_text("61691")
        owner, window = launch(exe, carded)
        explained(exe, env, owner, OLD_DRIVER, SETUP)
        if page(DEVICE) != "Test card · 8 GB":
            raise AssertionError(f"The window must name a card that it refuses, not {page(DEVICE)}")
        with Game(mailbox, "q2w8e5rt", app).playing() as game:
            told(game, "see why")
            if site.asked:
                raise AssertionError(f"A PC that cannot run BouBou must ask for nothing, not {site.asked}")
            # Corrected, the setup goes on, until the person pauses it.
            driver.write_text("61692")
            site.slow.set()
            click(ACTION)
            told(game, "Wait for BouBou")
            asks(site)
            shows("Getting ready", "Pause")
            said = page(AMOUNT), page(PERCENT)
            if not re.fullmatch(r"\d+ of [1-9]\d* MB \d+%", " ".join(said)) or page(BAR) is None:
                raise AssertionError(f"The window must say how far the download is, not {said}")
            check_startup(exe, env, owner)
            choose(exe, env, owner, "Pause")
            says(exe, env, owner, PAUSED)
            shows("Paused", "Resume")
            told(game, "paused")
        asked = len(site.asked)
        close(owner, window)

        # The pause outlives the app, and Resume fetches only the rest.
        owner, window = launch(exe, carded)
        says(exe, env, owner, PAUSED)
        time.sleep(2)
        if len(site.asked) != asked or value(OWN, PAUSE) != (1, winreg.REG_DWORD):
            raise AssertionError("A paused setup must stay paused and ask for nothing")
        shows("Paused", "Resume")
        choose(exe, env, owner, "Resume")
        path, part = asks(site)
        if path != "/runner.tar.gz" or not part or part.startswith("bytes=0-"):
            raise AssertionError(f"Resume must fetch only the rest, not {part}")
        # The window's button does the same as the menu.
        shows("Getting ready", "Pause")
        click(ACTION)
        shows("Paused", "Resume")
        if value(OWN, PAUSE) != (1, winreg.REG_DWORD):
            raise AssertionError("A pause in the window must be stored")
        time.sleep(1)
        asked = len(site.asked)
        time.sleep(1)
        if len(site.asked) != asked:
            raise AssertionError("A pause in the window must end the download")
        click(ACTION)
        asks(site)
        shows("Getting ready", "Pause")
        # Neither button nor X stops the download, and the window comes back.
        click(BACKGROUND)
        goes_on(site, "Run in background")
        show_setup(exe, env, owner)
        user32.PostMessageW(setup_window(), WM_CLOSE, 0, 0)
        goes_on(site, "closing")
        show_setup(exe, env, owner)
        # Quit does not wait for the download. The next launch goes on with it.
        began = time.monotonic()
        close(owner, window)
        if time.monotonic() - began > 10:
            raise AssertionError("Quit must end a download soon")
        site.slow.clear()
        owner, window = launch(exe, carded)
        with Game(mailbox, "u6i1o9pa", app, version=2, talk_key=True, profiles=["future:1b", MODELS]).playing() as game:
            says(exe, env, owner, TESTING, 60)
            shows("Trying a local reply", "Pause")
            told(game, "Wait for BouBou")
            (folder / "stopped").touch()
            (folder / "loaded").touch()
            shows("BouBou is ready.", None, 60)
            wait(lambda: not setup_window(), "the setup window to go away by itself")
            # The runner starts twice, for the test and for the game.
            menu = menu_with("BouBou\tConnected", *SILENT, show=f"{STATUS}\t{app}")
            says(exe, env, owner, [*menu[:-5], f"Voice in {app}…", *menu[-5:]], 60)
            welcome = game.welcome()
            if welcome.get("b") != game.boot or welcome.get("voice") is not False:
                raise AssertionError(f"The game must link without a new hello or voice, not {welcome}")
            if welcome.get("profile") != MODELS:
                raise AssertionError(f"BouBou must run the game's models, not {welcome.get('profile')}")
            answered(game, "Hello.")
        says(exe, env, owner, READY)
        close(owner, window)

        # With everything in place, a launch asks for nothing and loads nothing.
        asked = len(site.asked)
        (folder / "loading").unlink()
        owner, window = launch(exe, carded)
        says(exe, env, owner, READY)
        if len(site.asked) != asked or (folder / "loading").exists():
            raise AssertionError("A launch with a complete runner must neither download nor test it")
        # Then a second launch opens the menu, as in any other app.
        if start(exe, env).wait(timeout=20) != 0:
            raise AssertionError("A second launch must exit successfully")
        dismiss(owner, wait(lambda: menu_of(owner.pid), "the menu a second launch opens"))
        if setup_window():
            raise AssertionError("A complete runner must open no setup window")

        # A file that is damaged later is found when a game needs the runner. Repair replaces only
        # that file, and tries the runner again.
        damaged = folder / "runner/py/boubou_runner.py"
        whole = damaged.read_bytes()
        damaged.write_bytes(b"damaged")
        with Game(mailbox, "d3f7g2hj", app).playing():
            explained(exe, env, owner, DAMAGED)
        choose(exe, env, owner, "Repair")
        wait((folder / "loading").exists, "the repaired runner to load", 60)
        says(exe, env, owner, READY, 60)
        close(owner, window)
        if damaged.read_bytes() != whole or len(site.asked) != asked + 1:
            raise AssertionError(f"Repair must fetch one damaged file, not {site.asked[asked:]}")

        # A launch does the same by itself.
        asked = len(site.asked)
        (folder / "loading").unlink()
        damaged.write_bytes(b"damaged")
        owner, window = launch(exe, carded)
        says(exe, env, owner, READY, 60)
        # Last, because Windows moves no folder that Explorer may still hold.
        check_licenses(exe, env, owner, folder / "runner")
        close(owner, window)
        if damaged.read_bytes() != whole or len(site.asked) != asked + 1 \
                or not (folder / "loading").exists():
            raise AssertionError(f"A launch must fetch one damaged file, not {site.asked[asked:]}")


def check_log(data):
    """The app's log tells what the check has caused, in a limited size, and nothing private. The app
    finds the log through LOCALAPPDATA, so a log that this user has is not touched."""
    folder = data / "BouBou/logs"
    parts = {path.name: path.read_bytes() for path in folder.iterdir()}
    # src/modular/windows/log.rs
    if not parts.keys() <= {"boubou.log", "boubou.1.log", "boubou.2.log"} \
            or any(len(part) > 256 << 10 for part in parts.values()):
        raise AssertionError(f"The log must keep to its parts and their size, not {parts.keys()}")
    log = b"".join(parts.values()).decode("ascii")
    for event in ("started version=", "phase=Preparing", "phase=Connected", "phase=Released",
                  "setup=Standby", "setup=Downloading", "setup=Ready",
                  "runner=Loading profile=T1 version=",
                  "runner=Ended status=1\n", "runner=Ended status=71\n", "runner=Ended status=0\n",
                  "trouble=Options", "trouble=Failed", "trouble=Model", "trouble=Damaged", "quit\n"):
        if event not in log:
            raise AssertionError(f"The log must have {event!r}:\n{log}")
    # Every Windows path has a backslash, and an address has two slashes.
    for private in (*PRIVATE, "\\", "//"):
        if private in log:
            raise AssertionError(f"The log must not have {private!r}:\n{log}")


def check(exe, data):
    if subsystem(exe) != IMAGE_SUBSYSTEM_WINDOWS_GUI:
        raise AssertionError("The desktop app must not open a console")
    if user32.FindWindowW(CLASS, None):
        raise AssertionError("Another desktop owner is already running")
    # Only debug builds read the second one. It keeps the user's own shared folder out of the check.
    env = dict(os.environ, LOCALAPPDATA=str(data), BOUBOU_TEST_APPS=str(data / "apps"))

    restore(RUN, "BouBou", None)
    restore(OWN, OFFERED, None)
    restore(OWN, ASSISTANCE, None)
    restore(PROGRAMS, READER, None)
    restore(OWN, PAUSE, None)
    owner, window = launch(exe, env)
    command = value(RUN, "BouBou")
    if command is None or command[1] != winreg.REG_SZ or \
            os.path.normcase(command[0]) != os.path.normcase(f'"{exe}" --background'):
        raise AssertionError(f"The first launch must start this executable with Windows: {command}")
    if value(OWN, OFFERED) is None:
        raise AssertionError("The first launch must remember that it turned Start with Windows on")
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

    check_assistance(exe, env)
    check_reports(exe, env)
    check_troubles(exe, data, env)
    check_games(exe, data, env)
    check_setup(exe, data, env, data / "stand-in/pair")

    # The claim ends with the process, so the next launch owns BouBou again. Once the person
    # turned Start with Windows off, a launch leaves it off.
    restore(RUN, "BouBou", None)
    again, window = launch(exe, env)
    if value(RUN, "BouBou") is not None:
        raise AssertionError("A later launch must not turn Start with Windows back on")
    close(again, window)
    check_log(data)


def explain(data):
    """Print what the last game, the stand-in and the app left behind, for a check that failed."""
    for name in ("to_boubou.txt", "to_game.json", "stand-in-error.txt", "boubou.log"):
        for path in data.rglob(name):
            print(f"{name}:\n{path.read_text(encoding='utf-8', errors='replace')}", file=sys.stderr)


def main():
    exe = Path(sys.argv[1]).resolve()
    saved = value(RUN, "BouBou"), value(OWN, OFFERED), value(OWN, ASSISTANCE), value(PROGRAMS, READER), \
        value(OWN, PAUSE)
    try:
        with TemporaryDirectory(ignore_cleanup_errors=True) as data:
            try:
                check(exe, Path(data))
            except Exception:
                explain(Path(data))
                raise
            finally:
                end_launched()
    finally:
        restore(RUN, "BouBou", saved[0])
        restore(OWN, OFFERED, saved[1])
        restore(OWN, ASSISTANCE, saved[2])
        restore(PROGRAMS, READER, saved[3])
        restore(OWN, PAUSE, saved[4])
    print("The desktop owner started once per user, turned Start with Windows on once, kept its"
          " icon, showed its menu to a second launch, said how far a game was and why games got no"
          " answer, tried again when asked, remembered the choice about action assistance,"
          " opened the reports folder and the license texts or said why it could not,"
          " gave a game assistance with verified files, linked apps in the shared folder one after"
          " the other, approved a program for voice in one of them, downloaded a runner only for a"
          " PC that can run it, paused, resumed and repaired that, showed it in a window that only a"
          " person's launch opened, kept a small log without anything private, and quit when closed.")


if __name__ == "__main__":
    main()
