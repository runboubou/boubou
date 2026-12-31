"""Exercise the unsigned per-user Setup on a disposable Windows CI runner."""

import argparse
from contextlib import chdir, contextmanager
import ctypes
from ctypes import wintypes
import json
import ntpath
import os
from pathlib import Path
import shutil
import stat
import subprocess
import sys
from tempfile import TemporaryDirectory
import uuid
import xml.etree.ElementTree as ET

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "desktop/packaging/windows"))
import stage
from stage import APP, CLI, LAUNCHER, PACKAGE, TITLE, require

UNINSTALL = rf"Software\Microsoft\Windows\CurrentVersion\Uninstall\{PACKAGE}"
APPROVED = r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run"
LOCAL_APP_DATA = "f1b32785-6fba-4fcf-9d55-7b8e7f157091"
START_MENU = "625b53c3-ab48-4ec1-ba1f-a1ef4146fc19"
RECOVERY = "BouBouRecovery"
USER_PATH = ("Environment", "Path")
IMAGE_SUBSYSTEM_WINDOWS_CUI = 3
IDCANCEL, IDYES, IDNO = 2, 6, 7
# desktop/windows/uninstall.rs
LEFT, CANCELLED = 3, 5

# In the data folder. desktop/data/tests.rs has the complete list.
OURS = ["setup.log", "velopack-setup.exe", "BouBou-Setup.exe",
        "release.json", "logs/boubou.log", "reports/game-link-1766600000.txt",
        "cuda-cache/index"]
SNAPSHOT = "models/hub/models--ggerganov--whisper.cpp/snapshots/5359861c739e955e79d9a303bcbc70fb988958b1"
MODELS = [f"{SNAPSHOT}/ggml-base.bin", f"{SNAPSHOT}/ggml-tiny.bin.part"]
OTHERS = ["notes.txt", "voices/mine.wav", "reports/mine.txt", "models/proof.gguf", "models/hub/other.gguf",
          "models/install.lock", "api-key", "qwen/hub/other.gguf", "bin/other.exe",
          "previous/current/boubou-desktop.exe", "old/mine.txt"]


def known_folder(guid):
    shell = ctypes.WinDLL("shell32")
    get_folder = shell.SHGetKnownFolderPath
    get_folder.argtypes = [ctypes.c_void_p, wintypes.DWORD, wintypes.HANDLE,
                           ctypes.POINTER(ctypes.c_wchar_p)]
    get_folder.restype = ctypes.HRESULT
    free = ctypes.WinDLL("ole32").CoTaskMemFree
    free.argtypes = [ctypes.c_void_p]
    free.restype = None
    path = ctypes.c_wchar_p()
    folder_id = (ctypes.c_ubyte * 16).from_buffer_copy(uuid.UUID(guid).bytes_le)
    result = get_folder(folder_id, 0, None, ctypes.byref(path))
    if result != 0:
        raise OSError(f"SHGetKnownFolderPath({guid}) failed: {result & 0xFFFFFFFF:#x}")
    try:
        return Path(path.value)
    finally:
        free(path)


def manifest_level(mt, exe, scratch):
    manifest = scratch / "application.manifest"
    manifest.unlink(missing_ok=True)
    subprocess.run([mt, "-nologo", f"-inputresource:{exe};#1", f"-out:{manifest}"],
                   check=True, timeout=15)
    levels = ET.parse(manifest).findall(".//{urn:schemas-microsoft-com:asm.v3}requestedExecutionLevel")
    require(len(levels) == 1 and levels[0].get("level") == "asInvoker"
            and levels[0].get("uiAccess") == "false", f"{exe.name} must declare asInvoker/uiAccess=false")


def verify_icon(exe):
    require(ctypes.WinDLL("shell32").ExtractIconExW(str(exe), -1, None, None, 0) == 1,
            f"{exe.name} must have one icon")


def verify_receipt(read, root, exe, update, version):
    # Windows registry type IDs: REG_SZ=1, REG_DWORD=4. DisplayVersion is intentionally
    # shortened by Velopack; the installed sq.version keeps the prerelease version.
    for key, expected in {"DisplayName": (TITLE, 1), "Publisher": (TITLE, 1),
                          "DisplayVersion": (version.split("-", 1)[0].split("+", 1)[0], 1),
                          "NoModify": (1, 4), "NoRepair": (1, 4)}.items():
        require(read(key) == expected, f"Unexpected HKCU uninstall {key}")
    for key, expected in {"InstallLocation": root, "DisplayIcon": exe}.items():
        received, kind = read(key) or (None, None)
        require(kind == 1 and ntpath.normcase(received) == ntpath.normcase(expected),
                f"Unexpected HKCU uninstall {key}: {received}")
    for key, args in {"QuietUninstallString": "--uninstall --silent",
                      "UninstallString": "--uninstall"}.items():
        received, kind = read(key) or (None, None)
        command, sep, options = received.partition('" ') if kind == 1 else ("", "", "")
        require(sep and ntpath.normcase(command) == ntpath.normcase(f'"{update}') and options == args,
                f"Unexpected HKCU uninstall {key}: {received}")


def shortcut_target(shortcut):
    # Load the link without resolving or launching its target.
    script = ("[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; "
              "$lnk = (New-Object -ComObject WScript.Shell).CreateShortcut($env:PROOF_SHORTCUT); "
              "@($lnk.TargetPath, $lnk.WorkingDirectory, $lnk.Arguments) | ConvertTo-Json -Compress")
    return json.loads(subprocess.check_output(
        ["powershell.exe", "-NoProfile", "-NonInteractive", "-Command", script],
        env=dict(os.environ, PROOF_SHORTCUT=str(shortcut)), encoding="utf-8-sig", timeout=15))


def verify_file(root, relative, entry):
    relative = Path(relative)
    for parent in reversed(relative.parents):
        folder = root / parent
        info = folder.lstat()
        require(stat.S_ISDIR(info.st_mode) and not getattr(info, "st_file_attributes", 0)
                & stat.FILE_ATTRIBUTE_REPARSE_POINT, f"Proof directory was redirected: {folder}")
    path = root / relative
    info = path.lstat()
    require(stat.S_ISREG(info.st_mode) and not getattr(info, "st_file_attributes", 0)
            & stat.FILE_ATTRIBUTE_REPARSE_POINT, f"Proof file was redirected: {path}")
    require(info.st_size == entry["size"] and stage.digest_file(path) == entry["sha256"],
            f"{relative.as_posix()} differs from the recorded payload bytes")


def verify_installation(root, files):
    for entry in files.values():
        if installed := entry.get("installed_path"):
            verify_file(root, installed, entry)


@contextmanager
def command_lock(folder):
    """The lock that the installed CLI needs in the data folder `folder`. BouBou Setup makes it, Velopack's does not."""
    lock = folder / "command.lock"
    folder.mkdir(exist_ok=True)
    made = not os.path.lexists(lock)
    if made:
        lock.touch(exist_ok=False)
    try:
        yield lock
    finally:
        if made:
            lock.unlink()


def verify_cli(program, version, env):
    """`program` is the CLI of `version`, or starts it with the same output and exit code."""
    for argument, expected in (("--version", (0, f"boubou {version}\n")), ("no-such-command", (2, ""))):
        result = subprocess.run([program, argument], env=env, stdin=subprocess.DEVNULL, capture_output=True,
                                encoding="utf-8", timeout=60)
        require((result.returncode, result.stdout) == expected,
                f"{program} {argument} ended with {result.returncode} and {result.stdout!r}: {result.stderr}")


def run_uninstaller(root, files, log, env):
    # The pinned updater itself runs the installed desktop as its uninstall hook.
    # Check installed identity before invoking it, and never execute a registry command.
    verify_installation(root, files)
    subprocess.run([root / "Update.exe", "--uninstall", "--silent", "--log", log],
                   env=env, check=True, timeout=90)


def hold_startup_lock(ready):
    import msvcrt

    class Overlapped(ctypes.Structure):
        _fields_ = [("internal", ctypes.c_size_t), ("internal_high", ctypes.c_size_t),
                    ("offset", wintypes.DWORD), ("offset_high", wintypes.DWORD),
                    ("event", wintypes.HANDLE)]

    lock_file = ctypes.WinDLL("kernel32", use_last_error=True).LockFileEx
    lock_file.argtypes = [wintypes.HANDLE, wintypes.DWORD, wintypes.DWORD, wintypes.DWORD,
                          wintypes.DWORD, ctypes.POINTER(Overlapped)]
    lock_file.restype = wintypes.BOOL
    folder = known_folder(LOCAL_APP_DATA) / "BouBou"
    folder.mkdir(exist_ok=True)
    fail_immediately, exclusive = 1, 2  # LockFileEx flags
    with (folder / "startup.lock").open("ab") as lock:
        # The same exclusive range as Rust File::lock(), starting at byte zero.
        if not lock_file(msvcrt.get_osfhandle(lock.fileno()), fail_immediately | exclusive,
                         0, 0xFFFFFFFF, 0xFFFFFFFF,
                         ctypes.byref(Overlapped())):
            raise ctypes.WinError(ctypes.get_last_error())
        ready.touch()
        require(sys.stdin.buffer.read(1) == b"", "Startup lock holder expected EOF")


@contextmanager
def startup_lock_held(scratch, env, wait):
    ready = scratch / "startup-lock-ready"
    holder_env = dict(env, LOCALAPPDATA=str(scratch / "holder-local-data"))
    with subprocess.Popen(
        [sys.executable, "-B", "-c",
         "import sys; from pathlib import Path; from check_windows_installer import hold_startup_lock; "
         "hold_startup_lock(Path(sys.argv[1]))",
         ready],
        cwd=Path(__file__).resolve().parent, env=holder_env, stdin=subprocess.PIPE,
    ) as holder:
        try:
            def acquired():
                require(holder.poll() is None, "Startup lock holder exited before release")
                return ready.exists()

            wait(acquired, "the other process to acquire startup.lock", 10)
            yield
            require(holder.poll() is None, "Startup lock holder exited before release")
        finally:
            try:
                holder.communicate(timeout=5)  # EOF releases the lock before the holder exits.
            except subprocess.TimeoutExpired:
                holder.kill()
                holder.communicate(timeout=5)
                raise
        require(holder.returncode == 0, "Startup lock holder did not exit successfully")


def lay(home):
    """Fill the data folder `home` as BouBou does, put files of the player in it, beside it and behind a
    junction, and return those outside with their bytes."""
    for name in OURS + MODELS + OTHERS:
        path = home / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(name.encode())
    (home / MODELS[1]).write_bytes(bytes(3_000_000))
    outside = {}
    for name in (".boubou/apps/com.example.reader/to_game.json", "Zomboid/Lua/BouBou/to_game.json",
                 "Zomboid/Saves/proof.sav", "elsewhere/kernel"):
        path = home.parent / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(name.encode())
        outside[path] = name.encode()
    return outside


def files_in(home):
    """Every file in the data folder, but nothing behind a junction."""
    def junction(path):
        return getattr(path.lstat(), "st_file_attributes", 0) & stat.FILE_ATTRIBUTE_REPARSE_POINT

    found = []
    for folder, folders, names in os.walk(home):
        folders[:] = [name for name in folders if not junction(Path(folder) / name)]
        found += [(Path(folder) / name).relative_to(home).as_posix() for name in names]
    return sorted(found)


def value_names(reg, key):
    try:
        with reg.OpenKey(reg.HKEY_CURRENT_USER, key) as handle:
            return {reg.EnumValue(handle, index)[0] for index in range(reg.QueryInfoKey(handle)[1])}
    except FileNotFoundError:
        return set()


def uninstall_hook_result(hook):
    require(hook.communicate(timeout=10) == (b"", b"") and hook.returncode == 0,
            "Uninstall hook did not exit quietly and successfully")


def check(inventory, root, shortcut, scratch, mt, smoke, reg):
    version, files = inventory["version"], inventory["files"]
    setup = scratch / files["setup"]["path"]
    desktop = files["desktop"]

    def key_exists(hive, view=0):
        try:
            with reg.OpenKey(hive, UNINSTALL, 0, reg.KEY_READ | view):
                return True
        except FileNotFoundError:
            return False

    def registered_machine_wide():
        return any(key_exists(reg.HKEY_LOCAL_MACHINE, view)
                   for view in (reg.KEY_WOW64_32KEY, reg.KEY_WOW64_64KEY))

    def gone():
        return not any((os.path.lexists(root), os.path.lexists(shortcut),
                        key_exists(reg.HKEY_CURRENT_USER)))

    require(gone() and not registered_machine_wide(), "Proof package already exists")
    require(not smoke.user32.FindWindowW(smoke.CLASS, None), "Another desktop owner already runs")
    verify_file(scratch, files["setup"]["path"], files["setup"])
    manifest_level(mt, setup, scratch)
    temp = scratch / "install-temp"
    temp.mkdir()
    data = scratch / "local-data"
    env = dict(os.environ, LOCALAPPDATA=str(data), TEMP=str(temp), TMP=str(temp))
    exe, update = root / "current" / APP, root / "Update.exe"
    lock = root.parent / "BouBou/desktop.lock"
    run, own, name = smoke.RUN, smoke.OWN, "BouBou"
    settings = [(run, name), (own, smoke.OFFERED), (APPROVED, name),
                (own, smoke.PAUSE), (run, RECOVERY)]
    # This user's own programs with voice go and come back too.
    settings += [(smoke.PROGRAMS, app) for app in {smoke.READER} | value_names(reg, smoke.PROGRAMS)]
    command_folder = data / "BouBou/bin"
    settings.append((rf"{own}\Path", str(command_folder)))  # desktop/windows/command.rs
    user_path = smoke.value(*USER_PATH)
    saved = [(key, name, smoke.value(key, name)) for key, name in settings] + [(*USER_PATH, user_path)]
    log = scratch / "setup.log"
    uninstall_log = scratch / "uninstall.log"
    velopack_log = root.parent / f"velopack/velopack_{PACKAGE}.log"
    uninstalling = False

    def uninstall():
        run_uninstaller(root, files, uninstall_log, env)
        smoke.wait(gone, "uninstall to remove the directory, shortcut and HKCU registration", 25)

    def verify_desktop():
        verify_file(root, desktop["installed_path"], desktop)

    def uninstall_hook():
        verify_desktop()
        uninstall_hook_result(smoke.start(exe, env, "--veloapp-uninstall", version))

    def verify_no_desktop():
        require(not smoke.user32.FindWindowW(smoke.CLASS, None) and not lock.exists(),
                "Installer hook started the desktop owner")

    def install():
        subprocess.run([setup, "--silent", "--log", log], env=env, check=True, timeout=75)

    def uninstall_from_windows(*options, press=None, code=0):
        """Uninstall as the installed apps of Windows do, and return the output and the question."""
        verify_installation(root, files)
        process, said = smoke.start(exe, env, "--uninstall", *options), None
        if press:
            box, said = smoke.wait(lambda: smoke.message(process), "the question about the models")
            smoke.user32.PostMessageW(box, smoke.WM_COMMAND, press, 0)
        output, errors = process.communicate(timeout=90)
        require((process.returncode, errors) == (code, b""),
                f"--uninstall {options} ended with {process.returncode}, not {code}: {errors}")
        return output.decode("utf-8"), said

    def check_choices():
        """Uninstall with and without the models, asked and silently, while BouBou runs."""
        nonlocal uninstalling
        import _winapi
        home = data / "BouBou"
        # Python shares a file that it reads, but not for deletion.
        locked = home / "reports/game-link-1766600000.txt"
        for options, press, keep, in_use in (
                ((), IDYES, True, False), ((), IDNO, False, False), (("--silent",), None, True, False),
                (("--silent", "--remove-models"), None, False, True)):
            answer = {IDYES: "Yes", IDNO: "No", None: "no question"}[press]
            what = f"--uninstall {' '.join(options)} with {answer}"
            install()
            uninstalling = False
            owner, _ = smoke.launch(exe, env)
            smoke.wait((home / "serve/connection.json").is_file, "the owner's API connection")
            for key, silent in (("UninstallString", ""), ("QuietUninstallString", " --silent")):
                command, _ = smoke.value(UNINSTALL, key)
                require(ntpath.normcase(command) == ntpath.normcase(f'"{exe}" --uninstall{silent}'),
                        f"Windows would uninstall BouBou with {command}")
            outside = lay(home)
            junction = home / "cuda-cache/junction"
            _winapi.CreateJunction(str(data / "elsewhere"), str(junction))
            smoke.restore(own, smoke.PAUSE, (1, reg.REG_DWORD))
            smoke.restore(smoke.PROGRAMS, smoke.READER, (r"C:\Reader\Reader.exe", reg.REG_SZ))
            smoke.restore(run, RECOVERY, (f'"{home / "BouBou-Setup.exe"}" --recover', reg.REG_SZ))
            smoke.restore(APPROVED, name, disabled)
            # What BouBou Setup registers, between folders of the user.
            shutil.copyfile(exe.with_name(LAUNCHER), command_folder / "boubou.exe")
            smoke.restore(rf"{own}\Path", str(command_folder), (1, reg.REG_DWORD))
            smoke.restore(*USER_PATH, (rf"%USERPROFILE%\bin;{command_folder};C:\Other tools", reg.REG_EXPAND_SZ))
            before = files_in(home)
            require(set(OURS + MODELS + OTHERS) <= set(before), f"The data folder has only {before}")
            if press == IDYES:
                _, said = uninstall_from_windows(press=IDCANCEL, code=CANCELLED)
                require("Keep the downloaded models (4 MB)?" in said, f"The question must give the size: {said!r}")
                require(owner.poll() is None and files_in(home) == before and not gone(),
                        "A cancelled uninstall changed something")

            uninstalling = True
            if in_use:
                with locked.open("rb"):
                    output, _ = uninstall_from_windows(*options, press=press, code=LEFT)
                require(output.splitlines() == [f"Not deleted: {locked}"],
                        f"The uninstall must report only the file in use, not {output!r}")
            else:
                output, _ = uninstall_from_windows(*options, press=press)
                require(output == "", f"The uninstall reported {output!r}")
            smoke.wait(gone, f"{what} to remove the program", 25)
            require(owner.wait(timeout=20) == 0, "The running desktop must quit by itself")
            kept = OTHERS + MODELS * keep + ["reports/game-link-1766600000.txt"] * in_use
            require(files_in(home) == sorted(kept), f"{what} left {files_in(home)}")
            require(not os.path.lexists(junction), f"{what} left a junction")
            require(not velopack_log.exists(), f"{what} left {velopack_log}")
            for path, contents in outside.items():
                require(path.read_bytes() == contents, f"{what} changed {path}")
            left = [entry for entry in settings if smoke.value(*entry) is not None]
            require(left == [(APPROVED, name)], f"{what} left the settings {left}")
            require(smoke.value(*USER_PATH) == (r"%USERPROFILE%\bin;C:\Other tools", reg.REG_EXPAND_SZ),
                    f"{what} left the PATH {smoke.value(*USER_PATH)}")
            shutil.rmtree(data)

    try:
        for key, entry in settings:
            smoke.restore(key, entry, None)
        # The embedded package was checked before Setup. Setup itself runs the
        # install hook before returning, so installed bytes cannot be checked
        # before that hook; check them before the harness launches anything.
        install()
        setup_log = log.read_text(encoding="utf-8", errors="replace")
        require("Running --veloapp-install hook..." in setup_log and
                "Hook executed successfully" in setup_log, "Setup did not finish its install hook")
        verify_installation(root, files)
        require(smoke.subsystem(exe) == smoke.IMAGE_SUBSYSTEM_WINDOWS_GUI,
                "Installed desktop is not a GUI executable")
        # Not `env`: the launcher and the CLI ask Windows for this user's own folder.
        with command_lock(root.parent / "BouBou") as command:
            for program in (CLI, LAUNCHER):
                require(smoke.subsystem(exe.with_name(program)) == IMAGE_SUBSYSTEM_WINDOWS_CUI,
                        f"Installed {program} is not a console executable")
                verify_cli(exe.with_name(program), version, os.environ)
            with command.open("r+b"):
                refused = subprocess.run([exe.with_name(CLI), "--version"], stdin=subprocess.DEVNULL,
                                         capture_output=True, timeout=60)
            require((refused.returncode, refused.stdout) == (1, b""), "The installed CLI ran while its lock was taken")
        subprocess.run([exe, "--setup-check", version], env=env, check=True, timeout=90)
        worker = exe.with_name("boubou-whisper.exe")
        hidden = worker.with_suffix(".absent")
        worker.rename(hidden)
        try:
            partial = subprocess.run([exe, "--setup-check", version], env=env, timeout=90)
            require(partial.returncode != 0, "A desktop without a required worker passed its trial")
        finally:
            hidden.rename(worker)
        mixed = subprocess.run([exe, "--setup-check", "0.0.0-wrong-version"], env=env, timeout=30)
        require(mixed.returncode != 0, "The installed desktop passed another release's trial")
        for program in (update, exe.with_name(LAUNCHER)):
            manifest_level(mt, program, scratch)
        for program in (exe, root / stage.STUB):
            verify_icon(program)
        verify_receipt(lambda key: smoke.value(UNINSTALL, key), root, exe, update, version)
        require(not registered_machine_wide(), "Proof install registered machine-wide")
        require(shortcut.is_file(), "The per-user Start Menu shortcut is missing")
        target, working, arguments = shortcut_target(shortcut)
        require(Path(target) == exe and Path(working) == exe.parent and arguments == "",
                "Start Menu shortcut does not launch the installed desktop directly")
        require(all(smoke.value(key, entry) is None for key, entry in settings),
                "Silent Setup changed desktop settings")
        require(smoke.value(*USER_PATH) == user_path, "Velopack's own Setup changed the user's PATH")
        verify_no_desktop()

        foreign = (f'"{scratch / "other boubou.exe"}"', reg.REG_SZ)
        smoke.restore(run, name, foreign)
        uninstall_hook()
        require(smoke.value(run, name) == foreign, "Uninstall hook changed a foreign Run command")
        verify_no_desktop()

        owner, window = smoke.launch(exe, env)
        smoke.close(owner, window)
        require(smoke.value(run, name) == foreign, "First launch changed a foreign Run command")
        smoke.restore(run, name, None)
        smoke.restore(own, smoke.OFFERED, None)

        sibling_exe = scratch / APP
        shutil.copyfile(exe, sibling_exe)
        verify_file(scratch, APP, desktop)
        sibling, window = smoke.launch(sibling_exe, env)
        disabled = (b"\x03" + b"\x00" * 11, reg.REG_BINARY)
        smoke.restore(APPROVED, name, disabled)
        sibling_command = (f'"{sibling_exe}" --background', reg.REG_SZ)
        require(smoke.value(run, name) == sibling_command, "Sibling did not register its own command")
        uninstall_hook()
        require(smoke.value(run, name) == sibling_command, "Uninstall hook changed the sibling command")
        # A live sibling is not using the installed command, even if Run still points there.
        installed_command = (f'"{exe}" --background', reg.REG_SZ)
        smoke.restore(run, name, installed_command)
        trace = scratch / "startup-lock.stderr"
        waiting_hook = None
        try:
            with startup_lock_held(scratch, env, smoke.wait):
                # Give the GUI process an explicit stderr handle. The trace is emitted only
                # after its nonblocking lock attempt reports contention.
                with trace.open("wb") as stderr:
                    verify_desktop()
                    waiting_hook = subprocess.Popen(
                        [exe, "--veloapp-uninstall", version], env=dict(env, BOUBOU_TRACE="1"),
                        stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=stderr,
                    )

                def contended():
                    require(waiting_hook.poll() is None, "Uninstall hook exited before lock release")
                    return b"] startup.lock.contended \r\n" in trace.read_bytes()

                smoke.wait(contended, "the uninstall hook to contend for startup.lock", 10)
                require(smoke.value(run, name) == installed_command,
                        "Uninstall hook changed Run while startup.lock was held")
            require(waiting_hook.communicate(timeout=10) == (b"", None) and waiting_hook.returncode == 0,
                    "Uninstall hook did not exit successfully after lock release")
        finally:
            if waiting_hook is not None:
                if waiting_hook.poll() is None:
                    waiting_hook.kill()
                    waiting_hook.wait(timeout=5)
                waiting_hook.stdout.close()
        require(smoke.value(run, name) is None and smoke.value(APPROVED, name) == disabled
                and smoke.value(own, smoke.OFFERED) == sibling_command,
                "Uninstall hook did not remove only the installed command while the sibling ran")
        require(sibling.poll() is None and not smoke.menu_of(sibling.pid)
                and smoke.user32.FindWindowW(smoke.CLASS, None) == window,
                "Uninstall hook revealed or stopped the sibling owner")
        smoke.close(sibling, window)
        for key, entry in settings:
            smoke.restore(key, entry, None)

        verify_desktop()
        owner, window = smoke.launch(exe, env)
        pid = wintypes.DWORD()
        smoke.user32.GetWindowThreadProcessId(window, ctypes.byref(pid))
        require(pid.value == owner.pid and not smoke.user32.IsWindowVisible(window) and lock.is_file(),
                "The installed process did not become the hidden desktop owner")
        smoke.wait(lambda: smoke.icon(window, smoke.NIM_MODIFY), "the installed notification icon")
        verify_desktop()
        smoke.quiet(exe, env, owner, "when the installed app is opened again")
        require(owner.poll() is None and smoke.user32.FindWindowW(smoke.CLASS, None) == window,
                "A second launch did not keep the installed owner")
        require(smoke.value(run, name) == installed_command,
                "Start with Windows does not point to the installed app")
        smoke.close(owner, window)

        sentinels = {data / "BouBou/models/proof.gguf": b"model", data / "BouBou/NOTICE": b"notice",
                     scratch / "game/save/proof.sav": b"save", scratch / "game/mailbox/proof": b"game"}
        for path, contents in sentinels.items():
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(contents)
        offered = smoke.value(own, smoke.OFFERED)
        smoke.restore(APPROVED, name, disabled)
        # Change the disposable stub in place and keep the changed manifest valid XML.
        for role in ("launcher-stub", "app-manifest"):
            entry = files[role]
            relative = entry["installed_path"]
            verify_file(root, relative, entry)
            path = root / relative
            position = entry["size"] - (role == "launcher-stub")
            with path.open("r+b") as file:
                file.seek(position)
                original = file.read(1)
                file.seek(position)
                file.write(bytes([original[0] ^ 1]) if original else b"\n")
            try:
                try:
                    run_uninstaller(root, files, uninstall_log, env)
                except AssertionError as error:
                    if str(error) != f"{relative} differs from the recorded payload bytes":
                        raise
                else:
                    raise AssertionError(f"Uninstaller accepted a byte-changed {relative}")
            finally:
                with path.open("r+b") as file:
                    file.seek(position)
                    if original:
                        file.write(original)
                    else:
                        file.truncate()
            require(not uninstall_log.exists() and smoke.value(run, name) == installed_command,
                    "Refused uninstall nevertheless started Update.exe")
        uninstalling = True
        uninstall()
        require(smoke.value(run, name) is None, "Uninstall left its Start with Windows command")
        require(offered == installed_command and smoke.value(own, smoke.OFFERED) == offered and
                smoke.value(APPROVED, name) == disabled, "Uninstall did not preserve the startup choice")
        require(not registered_machine_wide() and not smoke.user32.FindWindowW(smoke.CLASS, None),
                "Uninstall left a desktop owner or machine-wide registration")
        for path, contents in sentinels.items():
            require(path.read_bytes() == contents, f"Uninstall changed external data: {path.name}")
        shutil.rmtree(data)
        check_choices()
    except Exception:
        if log.is_file():
            print(log.read_text(encoding="utf-8", errors="replace"), file=sys.stderr)
        smoke.end_launched()
        if not uninstalling and not gone():
            try:
                uninstall()
            except (OSError, AssertionError, ET.ParseError, subprocess.SubprocessError) as error:
                print(f"Proof cleanup could not safely finish: {error}", file=sys.stderr)
        if uninstall_log.is_file():
            print(uninstall_log.read_text(encoding="utf-8", errors="replace"), file=sys.stderr)
        if not gone():
            print(f"Proof installation residue ({root}, Start Menu or HKCU receipt) left for "
                  "disposable VM teardown; no manual removal was attempted.", file=sys.stderr)
        raise
    finally:
        for key, entry, previous in saved:
            smoke.restore(key, entry, previous)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("programs", type=Path, help="Cargo's output folder with the debug programs")
    parser.add_argument("--workers", type=Path, required=True)
    parser.add_argument("--inventory-output", type=Path, help="copy only the verified payload inventory JSON here")
    args = parser.parse_args()

    import winreg
    import check_windows_desktop as smoke

    programs = args.programs.resolve(strict=True)
    root = known_folder(LOCAL_APP_DATA).resolve(strict=True) / PACKAGE
    shortcut = known_folder(START_MENU) / "Programs" / f"{TITLE}.lnk"
    sdk = Path(os.environ["ProgramFiles(x86)"]) / "Windows Kits/10/bin"
    mt = max(sdk.glob("10.*/x64/mt.exe"), key=lambda path: tuple(map(int, path.parents[1].name.split("."))))
    with TemporaryDirectory(prefix="boubou-setup-proof-", dir=os.environ["RUNNER_TEMP"]) as folder:
        scratch = Path(folder).resolve(strict=True)
        inventory = stage.build(programs, scratch, args.workers)
        with chdir(scratch):
            check(inventory, root, shortcut, scratch, mt, smoke, winreg)
        if args.inventory_output is not None:
            shutil.copyfile(scratch / stage.INVENTORY, args.inventory_output)
    print("CI verified the manifest declarations and per-user location and registration on the hosted"
          " Windows runner. This does not verify standard-user execution or interactive UAC behavior.")
    print("Verified the unsigned Setup's embedded package before Setup ran, and installed bytes before"
          " harness launches or uninstall. Setup's own install hook ran before installed-byte verification.")
    print("One desktop owner launched, and Velopack's own silent removal cleared the installation and its"
          " startup registration without removing data.")
    print("The uninstall that Windows starts asked first, kept or removed the models as told, removed the"
          " other data and settings, reported a file in use, and left everything of the player.")


if __name__ == "__main__":
    main()
