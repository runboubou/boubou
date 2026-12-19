"""Run the Windows desktop owner: one per user, no console, one icon that survives an Explorer
restart, Start with Windows on only at the first launch, a second launch that opens its menu, and
it quits when asked. When games get no answer, the menu says why."""

import ctypes
import json
import msvcrt
import os
import struct
import subprocess
import sys
import time
import winreg
from contextlib import contextmanager
from ctypes import wintypes
from pathlib import Path
from tempfile import TemporaryDirectory

CLASS = "BouBou.Desktop"
RUN = r"Software\Microsoft\Windows\CurrentVersion\Run"
OWN = r"Software\BouBou"
OFFERED = "StartWithWindowsOffered"
WM_CLOSE = 0x0010
WM_KEYDOWN = 0x0100
MN_GETHMENU = 0x01E1
VK_ESCAPE = 0x1B
MENU_CLASS = "#32768"
MF_BYPOSITION = 0x0400
IMAGE_SUBSYSTEM_WINDOWS_GUI = 2

QUIET = ["BouBou", "", "Start with Windows", "", "Quit BouBou"]

user32 = ctypes.WinDLL("user32", use_last_error=True)
user32.FindWindowW.argtypes = [wintypes.LPCWSTR, wintypes.LPCWSTR]
user32.FindWindowW.restype = wintypes.HWND
user32.PostMessageW.argtypes = [wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM]
user32.PostMessageW.restype = wintypes.BOOL
user32.SendMessageW.argtypes = [wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM]
user32.SendMessageW.restype = wintypes.HMENU
user32.GetMenuItemCount.argtypes = [wintypes.HMENU]
user32.GetMenuItemCount.restype = ctypes.c_int
user32.GetMenuStringW.argtypes = [wintypes.HMENU, wintypes.UINT, wintypes.LPWSTR, ctypes.c_int,
                                  wintypes.UINT]
user32.GetMenuStringW.restype = ctypes.c_int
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


def dismiss(owner, menu):
    user32.PostMessageW(menu, WM_KEYDOWN, VK_ESCAPE, 0)
    wait(lambda: not menu_of(owner.pid), "Escape to dismiss the menu")


def opened(exe, env, owner):
    """What the owner's menu says when a second launch opens it."""
    if menu_of(owner.pid):
        raise AssertionError("The menu must stay closed until someone asks for it")
    if start(exe, env).wait(timeout=20) != 0:
        raise AssertionError("A second launch must exit successfully")
    menu = wait(lambda: menu_of(owner.pid), "the menu a second launch opens")
    said = rows(menu)
    dismiss(owner, menu)
    return said


def explained(exe, env, owner, cause, advice):
    """Wait until the owner's menu says why games get no answer, and nothing else."""
    expected = ["BouBou\tNeeds attention", cause, advice, *QUIET[1:]]
    deadline = time.monotonic() + 20
    while (said := opened(exe, env, owner)) != expected:
        if time.monotonic() > deadline:
            raise AssertionError(f"The menu must say {expected}, not {said}")


@contextmanager
def another_boubou():
    """Hold the mailbox writer lock as another BouBou would. The app asks Windows where it is and
    ignores LOCALAPPDATA, so this is the user's own lock."""
    folder = Path(os.environ["LOCALAPPDATA"], "boubou")
    folder.mkdir(exist_ok=True)
    with open(folder / "link.lock", "ab") as lock:
        msvcrt.locking(lock.fileno(), msvcrt.LK_NBLCK, 1)
        try:
            yield
        finally:
            msvcrt.locking(lock.fileno(), msvcrt.LK_UNLCK, 1)


def play(mailbox):
    """Say hello as a game does, then report a running game once BouBou has answered."""
    def say(**message):
        with open(mailbox / "to_boubou.txt", "a", encoding="utf-8", newline="\n") as lines:
            lines.write(json.dumps({"v": 1, "e": "k3h9x0qa", **message}) + "\n")

    say(s=1, t="hello", game="example", game_version="1", mod_version="1", save="save-1",
        name="Mara", instructions="Speak briefly.", tools=[], voices={},
        fallback={"no_answer": ["What?"], "refused": ["No."]})
    wait((mailbox / "to_game.json").exists, "BouBou to answer the game")
    say(s=2, t="status", ack=0, gen=0, paused=False, state={}, offered=[])


def check_troubles(exe, data, env):
    """What keeps games unanswered shows in the menu, which still quits."""
    owner, window = launch(exe, env, "--runner", data / "private")
    explained(exe, env, owner, "Some start options are missing or wrong.",
              "Use --runner, --index and --index-sha256 together.")
    close(owner, window)

    index, game = data / "private.json", data / "private-game"
    index.write_text("{}")
    mailbox = game / "Lua/Someone"
    mailbox.mkdir(parents=True)
    options = ["--runner", data / "private", "--index", index, "--index-sha256", "0" * 64,
               "--game-folder", game]
    with another_boubou():
        owner, window = launch(exe, env, *options)
        explained(exe, env, owner, "Another BouBou is answering games.",
                  "Quit the other copy, then restart this one.")
        close(owner, window)

    # The app looks at its runner only for a game, so a wrong digest stays quiet until then.
    owner, window = launch(exe, env, *options)
    if (said := opened(exe, env, owner)) != QUIET:
        raise AssertionError(f"The menu must stay quiet until a game connects, not say {said}")
    play(mailbox)
    explained(exe, env, owner, "BouBou stopped answering games.",
              "Quit BouBou, then start it again.")
    close(owner, window)


def check(exe, data):
    if subsystem(exe) != IMAGE_SUBSYSTEM_WINDOWS_GUI:
        raise AssertionError("The desktop app must not open a console")
    if user32.FindWindowW(CLASS, None):
        raise AssertionError("Another desktop owner is already running")
    env = dict(os.environ, LOCALAPPDATA=str(data))

    restore(RUN, "BouBou", None)
    restore(OWN, OFFERED, None)
    owner, window = launch(exe, env)
    command = value(RUN, "BouBou")
    if command is None or command[1] != winreg.REG_SZ or \
            os.path.normcase(command[0]) != os.path.normcase(f'"{exe}"'):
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

    check_troubles(exe, data, env)

    # The claim ends with the process, so the next launch owns BouBou again. Once the person
    # turned Start with Windows off, a launch leaves it off.
    restore(RUN, "BouBou", None)
    again, window = launch(exe, env)
    if value(RUN, "BouBou") is not None:
        raise AssertionError("A later launch must not turn Start with Windows back on")
    close(again, window)


def main():
    exe = Path(sys.argv[1]).resolve()
    saved = value(RUN, "BouBou"), value(OWN, OFFERED)
    try:
        with TemporaryDirectory(ignore_cleanup_errors=True) as data:
            try:
                check(exe, Path(data))
            finally:
                end_launched()
    finally:
        restore(RUN, "BouBou", saved[0])
        restore(OWN, OFFERED, saved[1])
    print("The desktop owner started once per user, turned Start with Windows on once, kept its"
          " icon, showed its menu to a second launch, said why games got no answer and quit when"
          " closed.")


if __name__ == "__main__":
    main()
