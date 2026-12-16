"""Run the Windows desktop owner: one per user, no console, one icon that survives an Explorer
restart, and it quits when asked."""

import ctypes
import os
import struct
import subprocess
import sys
import time
from ctypes import wintypes
from pathlib import Path
from tempfile import TemporaryDirectory

CLASS = "BouBou.Desktop"
WM_CLOSE = 0x0010
IMAGE_SUBSYSTEM_WINDOWS_GUI = 2

user32 = ctypes.WinDLL("user32", use_last_error=True)
user32.FindWindowW.argtypes = [wintypes.LPCWSTR, wintypes.LPCWSTR]
user32.FindWindowW.restype = wintypes.HWND
user32.PostMessageW.argtypes = [wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM]
user32.PostMessageW.restype = wintypes.BOOL
user32.IsWindowVisible.argtypes = [wintypes.HWND]
user32.IsWindowVisible.restype = wintypes.BOOL
user32.RegisterWindowMessageW.argtypes = [wintypes.LPCWSTR]
user32.RegisterWindowMessageW.restype = wintypes.UINT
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


def wait(condition, what, seconds=20):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        value = condition()
        if value:
            return value
        time.sleep(0.1)
    raise AssertionError(f"Timed out waiting for {what}")


def start(exe, env):
    return subprocess.Popen([exe], env=env, stdin=subprocess.DEVNULL,
                            stdout=subprocess.PIPE, stderr=subprocess.PIPE)


def check(exe, data):
    if subsystem(exe) != IMAGE_SUBSYSTEM_WINDOWS_GUI:
        raise AssertionError("The desktop app must not open a console")
    if user32.FindWindowW(CLASS, None):
        raise AssertionError("Another desktop owner is already running")
    env = dict(os.environ, LOCALAPPDATA=str(data))

    owner = start(exe, env)
    window = wait(lambda: user32.FindWindowW(CLASS, None), "the owner window")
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

    # A second launch for the same user leaves the owner alone and exits at once.
    second = start(exe, env)
    if second.wait(timeout=20) != 0:
        raise AssertionError("A second launch must exit successfully")
    if owner.poll() is not None or user32.FindWindowW(CLASS, None) != window:
        raise AssertionError("A second launch must keep the first owner")

    if not user32.PostMessageW(window, WM_CLOSE, 0, 0):
        raise ctypes.WinError(ctypes.get_last_error())
    if owner.wait(timeout=20) != 0:
        raise AssertionError("The owner must exit successfully when closed")
    out, err = owner.communicate()
    if out or err:
        raise AssertionError("The owner must not write to standard output or error")

    # The claim ends with the process, so the next launch owns BouBou again.
    again = start(exe, env)
    window = wait(lambda: user32.FindWindowW(CLASS, None), "a new owner window")
    user32.PostMessageW(window, WM_CLOSE, 0, 0)
    if again.wait(timeout=20) != 0:
        raise AssertionError("The next owner must exit successfully when closed")


def main():
    exe = Path(sys.argv[1]).resolve()
    with TemporaryDirectory() as data:
        check(exe, Path(data))
    print("The desktop owner started once per user, kept its icon and quit when closed.")


if __name__ == "__main__":
    main()
