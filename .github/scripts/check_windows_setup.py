"""Install, update and recover the Windows desktop with BouBou Setup: it leaves a game and a running command
alone, goes back when a version does not start, never installs an older one, and finishes at the next sign-in
after it was cut off. The programs and `boubou` in a terminal are always those of one version."""

import ctypes
import ntpath
import os
from pathlib import Path
import shutil
import subprocess
import sys
from tempfile import TemporaryDirectory
import time
import winreg

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "desktop/packaging/windows"))
import check_windows_desktop as smoke
from check_windows_host import console, service
from check_windows_installer import (APP, LAUNCHER, LOCAL_APP_DATA, MODELS, PACKAGE, START_MENU, UNINSTALL, USER_PATH,
                                     known_folder, require, verify_cli, verify_icon, verify_installation, verify_receipt)
import pair
import stage

kernel32 = ctypes.WinDLL("kernel32")
kernel32.CreateJobObjectW.restype = smoke.wintypes.HANDLE
kernel32.AssignProcessToJobObject.argtypes = [smoke.wintypes.HANDLE, smoke.wintypes.HANDLE]
kernel32.TerminateJobObject.argtypes = [smoke.wintypes.HANDLE, smoke.wintypes.UINT]

RECOVERY = "BouBouRecovery"
# desktop/windows/setup.rs
DONE, GAME, BUSY, UNCHANGED, WENT_BACK, REMOVED, UNFINISHED, UNRECOGNIZED = 0, 1, 2, 3, 4, 5, 6, 9
UNAVAILABLE = 10
UNINSTALL_UNRECOGNIZED = 8  # desktop/windows/uninstall.rs
BROKEN = "0.0.12-boubouproof"
# Existing files must survive an update or rollback.
PLAYER = ["models/proof", "reports/game-link-1766600000.txt", "cuda-cache/index", *MODELS]
# Folders of the user, to stay as they are written here.
FOREIGN_PATH = (r"%USERPROFILE%\bin;C:\Other tools", winreg.REG_EXPAND_SZ)


def build(scratch):
    """The Setups of versions A and B and of one whose desktop never starts, and the files of A and B by version."""
    _, receipts = pair.build_pair(scratch)
    files = {record["version"]: record["files"] for record in pair.verify_pair(scratch, receipts)}
    broken = scratch / "C"
    broken.mkdir()
    programs = stage.programs(scratch / "target" / pair.TARGET / "debug")
    programs["desktop"] = Path(os.environ["SystemRoot"], "System32/where.exe")
    stage.pack(programs, broken, version=BROKEN, tool=scratch / "tool", texts=scratch / "licenses")
    setups = [scratch / f"BouBou-Setup-{slot}.exe" for slot in (*pair.SLOTS, "C")]
    source = scratch / "src"
    pair.set_fixture_version(source, *((source / name).read_text(encoding="utf-8")
                                       for name in ("Cargo.toml", "Cargo.lock")), BROKEN)
    pair.build_setup(source, scratch / "target", BROKEN, broken / "pack" / stage.SETUP, setups[-1])
    for setup in setups:
        verify_icon(setup)
    return setups, files


class Machine:
    def __init__(self, local, files):
        self.files = files
        # The installed `boubou` takes no other data folder for its lock, so this is the user's own.
        self.data, self.root = local / "BouBou", local / PACKAGE
        self.exe, self.previous = self.root / "current" / APP, self.data / "previous"
        self.terminal = self.data / "bin/boubou.exe"
        self.env = dict(os.environ, LOCALAPPDATA=str(local))

    def installed(self):
        try:
            manifest = (self.root / "current/sq.version").read_text(encoding="utf-8")
        except OSError:
            return None
        return manifest.split("<version>")[1].split("</version>")[0]

    def owner(self):
        return smoke.user32.FindWindowW(smoke.CLASS, None)

    def setup(self, path, expected, cwd=None):
        code = subprocess.run([path, "--silent"], env=self.env, cwd=cwd, timeout=150).returncode
        if code != expected:
            log = self.data / "setup.log"
            print(log.read_text(encoding="utf-8", errors="replace") if log.exists() else "No log",
                  file=sys.stderr)
        require(code == expected, f"{path.name} ended with {code}, not {expected}")

    def settled(self, version, what, background=True):
        """Version `version` runs, is what Windows lists, and nothing of a switch is left. It shows no
        window of its own in the `background`, as when a person did not ask for it."""
        window = smoke.wait(self.owner, f"BouBou to run {what}")
        pid = smoke.wintypes.DWORD()
        smoke.user32.GetWindowThreadProcessId(window, ctypes.byref(pid))
        query = f"(Get-CimInstance Win32_Process -Filter 'ProcessId={pid.value}').CommandLine"
        command = subprocess.run(["powershell", "-NoProfile", "-Command", query], check=True,
                                 capture_output=True, text=True, timeout=60).stdout.strip()
        require(APP in command and command.endswith("--background") == background,
                f"BouBou was started as {command} {what}")
        require(self.installed() == version, f"{self.installed()} is installed {what}, not {version}")
        verify_receipt(lambda key: smoke.value(UNINSTALL, key), self.root, self.exe, self.exe, version)
        require(not self.previous.exists() and smoke.value(smoke.RUN, RECOVERY) is None,
                f"Setup left an unfinished switch {what}")
        self.untouched(what)
        verify_installation(self.root, self.files[version])
        require(stage.digest_file(self.terminal) == stage.digest_file(self.exe.with_name(LAUNCHER)),
                f"`boubou` is the launcher of another version {what}")
        verify_cli(self.terminal, version, self.env)
        path, kind = smoke.value(*USER_PATH)
        ours = [ntpath.normcase(entry) == ntpath.normcase(self.terminal.parent) for entry in path.split(";")]
        others = ";".join(entry for entry, own in zip(path.split(";"), ours) if not own)
        require(sum(ours) == 1 and (others, kind) == FOREIGN_PATH, f"The user's PATH is {path} {what}")


    def untouched(self, what):
        for name in PLAYER:
            require((self.data / name).read_bytes() == name.encode(), f"Setup changed {name} {what}")

    def no_terminal(self, what):
        require(not self.terminal.exists() and smoke.value(*USER_PATH) == FOREIGN_PATH,
                f"`boubou` or its PATH entry is left {what}")

    def quit(self):
        if window := self.owner():
            smoke.user32.PostMessageW(window, smoke.WM_CLOSE, 0, 0)
        smoke.wait(lambda: not self.owner(), "BouBou to quit")

    def cut(self, setup, moment, there, what):
        """End Setup and what it started at one moment, as a power cut would, with version `there` in the
        app folder. `taskkill /T` misses what starts meanwhile, and Velopack's installer would then go on
        during the recovery."""
        process = subprocess.Popen([setup, "--silent"], env=self.env)
        job = kernel32.CreateJobObjectW(None, None)
        require(kernel32.AssignProcessToJobObject(job, int(process._handle)), "Setup is in no job")
        deadline = time.monotonic() + 60
        while not moment():
            require(process.poll() is None and time.monotonic() < deadline, f"Missed {what}")
        require(kernel32.TerminateJobObject(job, 1), f"Setup was not ended {what}")
        process.wait(timeout=20)  # Until then it can still hold the desktop's lock.
        require(self.previous.exists(), f"Setup had already finished {what}")
        require(self.installed() == there, f"{self.installed()} is there {what}, not {there}")
        if there:
            for cli in (self.terminal, self.exe.with_name("boubou-cli.exe"), self.exe.with_name("BOUBOU-CLI.EXE")):
                held = subprocess.run([cli, "--version"], env=self.env, capture_output=True, timeout=25)
                require(held.returncode and not held.stdout, f"An uncommitted command ran {what}")
        require(smoke.value(smoke.RUN, RECOVERY) is not None, f"Nothing would recover {what}")
        smoke.wait(lambda: not self.owner(), "the ended programs to close")


def check(machine, a, b, broken, scratch):
    old, new = pair.VERSIONS

    def trial():
        # Setup has restored the guarded uninstall entry before the trial.
        version = smoke.value(UNINSTALL, "DisplayVersion")
        command = smoke.value(UNINSTALL, "UninstallString")
        return version and version[0] == new.split("-")[0] and command and APP in command[0]

    def withdraw():
        marker = b.with_suffix(".withdrawn")
        with subprocess.Popen([b, "--silent"], env=machine.env) as process:
            try:
                smoke.wait(lambda: trial() or process.poll() is not None, "the new trial", 90)
                require(process.poll() is None, "Setup exited before withdrawal")
                marker.touch()
                require(process.wait(timeout=90) == UNAVAILABLE, "Setup accepted a withdrawn release")
            finally:
                marker.unlink(missing_ok=True)

    for name in PLAYER:
        proof = machine.data / name
        proof.parent.mkdir(parents=True, exist_ok=True)
        proof.write_bytes(name.encode())
    smoke.restore(*USER_PATH, FOREIGN_PATH)

    # A lone updater without a pending install is not ours to delete.
    machine.root.mkdir()
    (machine.root / "Update.exe").write_bytes(b"keep")
    saved = scratch / "unrecognized"
    try:
        machine.setup(a, UNRECOGNIZED)
    finally:
        shutil.move(machine.root, saved)
    require(not (machine.data / "command.lock").read_bytes() and smoke.value(smoke.RUN, RECOVERY) is None,
            "Refusal started a recovery")
    require((saved / "Update.exe").read_bytes() == b"keep", "Setup changed an unrecognized installation")

    withdraw()
    require(machine.installed() is None and not machine.owner(), "A withdrawn first install ran")
    machine.no_terminal("after withdrawal")
    machine.setup(broken, REMOVED)
    require(machine.installed() is None and smoke.value(UNINSTALL, "DisplayVersion") is None,
            "Setup kept a first version that does not start")
    require(not (machine.root.parent / f"velopack/velopack_{PACKAGE}.log").exists(),
            "Setup left a log of Velopack")
    machine.untouched("after a first version that does not start")
    machine.no_terminal("after a first version that does not start")
    # The tray must not keep the caller's working directory open.
    with TemporaryDirectory(dir=scratch) as downloads:
        machine.setup(a, DONE, cwd=downloads)
        machine.settled(old, "after the first install")
    machine.quit()

    # A cut after the hook can leave the files and shortcut without an Installed apps entry.
    for field in ("DisplayName", "InstallLocation", "UninstallString", "QuietUninstallString"):
        smoke.restore(UNINSTALL, field, None)
    shortcut = known_folder(START_MENU) / "Programs/BouBou.lnk"
    shortcut.unlink()
    license_file = next(p for p in (machine.exe.parent / "licenses").rglob("*") if p.is_file())
    license_file.unlink()
    saved_setup = machine.data / "BouBou-Setup.exe"
    shutil.copyfile(a, saved_setup)
    lock = machine.data / "command.lock"
    lock.write_bytes(b"BouBou install")
    # A second Setup must not displace the first while its recovery program is still open.
    with saved_setup.open("rb"):
        machine.setup(b, UNCHANGED)
    require(machine.installed() == old and lock.read_bytes() == b"BouBou install"
            and stage.digest_file(saved_setup) == stage.digest_file(a), "Setup lost the pending first install")
    require(subprocess.run([saved_setup, "--recover", "--silent"], env=machine.env, timeout=120).returncode == 0,
            "Could not recover an interrupted first installation")
    machine.settled(old, "after restoring the first registration")
    require(shortcut.is_file() and license_file.is_file(), "First-install recovery left a partial package")
    machine.quit()

    # A fresh, verified Setup can also take over when the saved program is unavailable.
    saved_setup.unlink(missing_ok=True)
    license_file.unlink()
    lock.write_bytes(b"BouBou install")
    # Block the inner installer after the old tree is set aside. The next run must still recover.
    with (machine.data / "velopack-setup.exe").open("wb"):
        machine.setup(a, UNFINISHED)
    require(not machine.root.exists() and lock.read_bytes() == b"BouBou install"
            and smoke.value(smoke.RUN, RECOVERY) is not None, "A failed replay lost first-install recovery")
    machine.setup(a, DONE)
    machine.settled(old, "after restarting the first install from a fresh Setup")
    require(license_file.is_file(), "Fresh Setup accepted an incomplete first install")
    machine.quit()

    # Losing either entry used to pass the trial and leave a broken installation.
    for missing in (machine.exe.with_name(LAUNCHER), machine.root / "Update.exe"):
        missing.unlink()
        if missing.name == LAUNCHER:
            machine.terminal.unlink()
            withdraw()
            require(machine.installed() == old and not machine.terminal.exists(),
                    "A withdrawn release supplied the missing launcher")
            smoke.wait(machine.owner, "the damaged previous version to reopen")
            machine.quit()
            machine.cut(a, machine.previous.exists, None, "during a repair with no launcher")
        machine.setup(a, DONE)
        machine.settled(old, f"after repairing {missing.name}")
        machine.quit()

    game_folder = scratch / "game"
    game_folder.mkdir()
    owner, window = smoke.launch(machine.exe, machine.env, "--game-folder", game_folder)
    with smoke.paused_game(game_folder):
        machine.setup(b, GAME)
        require(owner.poll() is None and machine.owner() == window and machine.installed() == old,
                "Setup did not leave a game alone")
        require(smoke.value(smoke.RUN, RECOVERY) is None, "Setup changed something although a game runs")
        refused = subprocess.run([machine.exe, "--uninstall", "--silent"], env=machine.env, timeout=60)
        require(refused.returncode == GAME, f"--uninstall ended with {refused.returncode} during a game")
        require(owner.poll() is None and machine.owner() == window, "--uninstall did not leave a game alone")
        require(machine.installed() == old, "--uninstall removed the program during a game")
        machine.untouched("although it was not to be uninstalled during a game")
    time.sleep(6)  # BouBou gives a silent game up after five seconds.
    # Only the command holds Setup off now, because the desktop would quit.
    with console(), service(machine.terminal, scratch / "service", None, offline=True):
        machine.setup(a, DONE)
        machine.setup(b, BUSY)
        require(owner.poll() is None and machine.owner() == window and machine.installed() == old,
                "Setup did not leave a running command alone")

    with open(machine.root / "current/sq.version", "rb"):  # Windows moves no folder with an open file.
        machine.setup(b, UNCHANGED)
    require(owner.wait(timeout=5) == 0, "The old version must quit by itself")
    machine.settled(old, "after a failed rename")

    machine.cut(b, machine.previous.exists, None, "before the new version was there")
    command = smoke.value(smoke.RUN, RECOVERY)[0]
    require(len(command) <= 260, "Windows runs no longer command at sign-in")
    require(subprocess.run(command, env=machine.env, timeout=60).returncode == 0, "Recovery failed")
    machine.settled(old, "after a cut before the new version was there")

    withdraw()
    machine.settled(old, "after withdrawal during the update trial")
    machine.cut(b, trial, new, "after the new version was there")
    refused = subprocess.run([machine.exe, "--uninstall", "--silent"], env=machine.env, timeout=25)
    require(refused.returncode and machine.previous.exists() and machine.installed() == new,
            "Settings removed an uncommitted installation")
    # The person opens BouBou before anything else has run.
    require(subprocess.run([machine.exe], env=machine.env, cwd=machine.exe.parent, timeout=20).returncode == 0,
            "The new version must step aside even when launched in its own directory")
    smoke.wait(lambda: not machine.previous.exists(), "BouBou to finish the switch", 60)
    smoke.wait(lambda: smoke.value(smoke.RUN, RECOVERY) is None, "the recovery to end")
    machine.settled(old, "after a cut with the new version there", background=False)

    (machine.exe.parent / "my-save").write_bytes(b"keep")
    machine.setup(b, DONE)
    machine.settled(new, "after an update")
    saved, = machine.data.glob(f"incomplete-*/{PACKAGE}/current/my-save")
    require(saved.read_bytes() == b"keep", "An update removed an unrelated file")
    window = machine.owner()
    machine.setup(a, DONE)
    machine.settled(new, "after the Setup of an older version")
    require(machine.owner() == window, "The Setup of an older version restarted BouBou")
    before = set(machine.data.glob("incomplete-*"))
    machine.setup(broken, WENT_BACK)
    machine.settled(new, "after a version that does not start")
    require(set(machine.data.glob("incomplete-*")) == before, "Setup retained a known failed package")

    # Cut off after the switch, and BouBou itself started first at the next sign-in.
    window = machine.owner()
    smoke.restore(smoke.RUN, RECOVERY, (command, winreg.REG_SZ))
    require(subprocess.run([b, "--recover"], env=machine.env, timeout=60).returncode == 0, "Recovery failed")
    machine.settled(new, "after a cut that came after the switch")
    require(machine.owner() == window, "Recovery restarted BouBou")
    foreign = machine.root / "personal"
    foreign.write_bytes(b"keep")
    refused = subprocess.run([machine.exe, "--uninstall", "--silent"], env=machine.env, timeout=30)
    require(refused.returncode == UNINSTALL_UNRECOGNIZED and machine.owner() == window and foreign.read_bytes() == b"keep",
            "Uninstall ignored an unknown file or stopped BouBou before checking")
    foreign.unlink()
    machine.quit()

    removed = subprocess.run([machine.exe, "--uninstall", "--silent"], env=machine.env, timeout=90)
    require(removed.returncode == 0, f"--uninstall ended with {removed.returncode}")
    smoke.wait(lambda: not machine.root.exists(), "the uninstall to remove the program", 25)
    require(saved.read_bytes() == b"keep", "Uninstall reached into a preserved release")
    machine.no_terminal("after the uninstall")


def main():
    local = known_folder(LOCAL_APP_DATA)
    require(not (local / PACKAGE).exists(), "BouBou is already installed here")
    require(not (local / "BouBou").exists(), "BouBou already has data here")
    require(not smoke.user32.FindWindowW(smoke.CLASS, None), "BouBou already runs here")
    settings = [(smoke.RUN, "BouBou"), (smoke.RUN, RECOVERY), (smoke.OWN, smoke.OFFERED), USER_PATH]
    saved = [smoke.value(*setting) for setting in settings]
    with TemporaryDirectory(prefix="bp-", dir=os.environ["RUNNER_TEMP"]) as scratch:
        scratch = Path(scratch).resolve()
        setups, files = build(scratch)
        machine = Machine(local, files)
        try:
            check(machine, *setups, scratch)
        finally:
            smoke.end_launched()
            subprocess.run(["taskkill", "/F", "/IM", APP], capture_output=True)
            if (update := machine.root / "Update.exe").exists():
                subprocess.run([update, "--uninstall", "--silent"], env=machine.env, timeout=90)
            for setting, value in zip(settings, saved):
                smoke.restore(*setting, value)
            shutil.rmtree(machine.data, ignore_errors=True)
    print("BouBou Setup installed, updated, left a game and a running command alone, brought the version before"
          " back, kept a newer one, and kept `boubou` in the terminal at the installed version.")


if __name__ == "__main__":
    main()
