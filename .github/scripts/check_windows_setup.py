"""Install, update and recover the Windows desktop with BouBou Setup: it leaves a game alone, goes
back when a version does not start, and finishes at the next sign-in after it was cut off."""

import ctypes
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
from check_windows_installer import APP, LOCAL_APP_DATA, PACKAGE, UNINSTALL, known_folder, require, verify_icon
import pair
import stage

kernel32 = ctypes.WinDLL("kernel32")
kernel32.CreateJobObjectW.restype = smoke.wintypes.HANDLE
kernel32.AssignProcessToJobObject.argtypes = [smoke.wintypes.HANDLE, smoke.wintypes.HANDLE]
kernel32.TerminateJobObject.argtypes = [smoke.wintypes.HANDLE, smoke.wintypes.UINT]

RECOVERY = "BouBouRecovery"
# desktop/windows/setup.rs
DONE, GAME, UNCHANGED, WENT_BACK, REMOVED = 0, 1, 3, 4, 5
BROKEN = "0.0.12-boubouproof"
# What a player has from an earlier installation. An uninstall would remove all but the first.
PLAYER = ["models/proof", "reports/game-link-1766600000.txt", "cuda-cache/index",
          "decision/0123456789abcdef0123456789abcdef01234567/model.safetensors",
          "runner/0123456789abcdef/index.json", "runner/0123456789abcdef/runner/model/qwen.gguf"]


def build(scratch):
    """The three Setups: versions A and B, and one whose desktop never starts."""
    _, receipts = pair.build_pair(scratch)
    pair.verify_pair(scratch, receipts)
    broken = scratch / "C"
    broken.mkdir()
    shutil.copyfile(Path(os.environ["SystemRoot"], "System32/where.exe"), broken / APP)
    stage.pack(broken / APP, broken, version=BROKEN, tool=scratch / "tool", texts=scratch / "licenses")
    setups = []
    for slot in (*pair.SLOTS, "C"):
        setups.append(scratch / f"BouBou-Setup-{slot}.exe")
        pair.build_setup(scratch / "src", scratch / "target", pair.VERSIONS[1],
                         scratch / slot / "pack" / stage.SETUP, setups[-1])
        verify_icon(setups[-1])
    return setups


class Machine:
    def __init__(self, data):
        self.data, self.root = data / "BouBou", known_folder(LOCAL_APP_DATA) / PACKAGE
        self.exe, self.previous = self.root / "current" / APP, self.data / "previous"
        self.env = dict(os.environ, LOCALAPPDATA=str(data))

    def installed(self):
        try:
            manifest = (self.root / "current/sq.version").read_text(encoding="utf-8")
        except OSError:
            return None
        return manifest.split("<version>")[1].split("</version>")[0]

    def owner(self):
        return smoke.user32.FindWindowW(smoke.CLASS, None)

    def setup(self, path, expected):
        code = subprocess.run([path, "--silent"], env=self.env, timeout=150).returncode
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
        listed = smoke.value(UNINSTALL, "DisplayVersion")
        require(listed and listed[0] == version.split("-")[0], f"Windows lists {listed} {what}")
        require(not self.previous.exists() and smoke.value(smoke.RUN, RECOVERY) is None,
                f"Setup left an unfinished switch {what}")
        self.untouched(what)
        command, _ = smoke.value(UNINSTALL, "UninstallString")
        require(command.lower() == f'"{self.exe}" --uninstall'.lower(),
                f"Windows would uninstall BouBou with {command} {what}")

    def untouched(self, what):
        for name in PLAYER:
            require((self.data / name).read_bytes() == name.encode(), f"Setup changed {name} {what}")

    def quit(self):
        if window := self.owner():
            smoke.user32.PostMessageW(window, smoke.WM_CLOSE, 0, 0)
        smoke.wait(lambda: not self.owner(), "BouBou to quit")

    def cut(self, setup, moment, what):
        """End Setup and what it started at one moment, as a power cut would. `taskkill /T` misses
        what starts meanwhile, and Velopack's installer would then go on during the recovery."""
        process = subprocess.Popen([setup, "--silent"], env=self.env)
        job = kernel32.CreateJobObjectW(None, None)
        require(kernel32.AssignProcessToJobObject(job, int(process._handle)), "Setup is in no job")
        deadline = time.monotonic() + 60
        while not moment():
            require(process.poll() is None and time.monotonic() < deadline, f"Missed {what}")
        require(kernel32.TerminateJobObject(job, 1), f"Setup was not ended {what}")
        process.wait(timeout=20)  # Until then it can still hold the desktop's lock.
        require(self.previous.exists(), f"Setup had already finished {what}")
        require(smoke.value(smoke.RUN, RECOVERY) is not None, f"Nothing would recover {what}")
        smoke.wait(lambda: not self.owner(), "the ended programs to close")


def check(machine, a, b, broken, game_folder):
    old, new = pair.VERSIONS
    for name in PLAYER:
        proof = machine.data / name
        proof.parent.mkdir(parents=True, exist_ok=True)
        proof.write_bytes(name.encode())

    machine.setup(broken, REMOVED)
    require(machine.installed() is None and smoke.value(UNINSTALL, "DisplayVersion") is None,
            "Setup kept a first version that does not start")
    require(not (machine.root.parent / f"velopack/velopack_{PACKAGE}.log").exists(),
            "Setup left a log of Velopack")
    machine.untouched("after a first version that does not start")
    machine.setup(a, DONE)
    machine.settled(old, "after the first install")
    machine.quit()

    # A game that paused before its runner started counts too.
    mailbox = game_folder / "Lua/Someone"
    mailbox.mkdir(parents=True)
    unused = machine.data / "no-runner"
    owner, window = smoke.launch(machine.exe, machine.env, "--runner", unused, "--index", unused,
                                 "--index-sha256", "0" * 64, "--game-folder", game_folder)
    game = smoke.Game(mailbox, "k3h9x0qa")
    for _ in range(3):
        game.say(t="status", ack=0, gen=0, paused=True, state={}, offered=[])
        time.sleep(0.5)
    machine.setup(b, GAME)
    require(owner.poll() is None and machine.owner() == window and machine.installed() == old,
            "Setup did not leave a game alone")
    require(smoke.value(smoke.RUN, RECOVERY) is None, "Setup changed something although a game runs")
    game.say(t="status", ack=0, gen=0, paused=True, state={}, offered=[])
    refused = subprocess.run([machine.exe, "--uninstall", "--silent"], env=machine.env, timeout=60)
    require(refused.returncode == GAME, f"--uninstall ended with {refused.returncode} during a game")
    require(owner.poll() is None and machine.owner() == window, "--uninstall did not leave a game alone")
    require(machine.installed() == old, "--uninstall removed the program during a game")
    machine.untouched("although it was not to be uninstalled during a game")
    time.sleep(6)  # BouBou gives a silent game up after five seconds.
    machine.setup(b, DONE)
    require(owner.wait(timeout=5) == 0, "The old version must quit by itself")
    machine.settled(new, "after an update")

    with open(machine.root / "current/sq.version", "rb"):  # Windows moves no folder with an open file.
        machine.setup(a, UNCHANGED)
    machine.settled(new, "after a failed rename")
    machine.setup(broken, WENT_BACK)
    machine.settled(new, "after a version that does not start")

    machine.cut(a, machine.previous.exists, "before the new version was there")
    command = smoke.value(smoke.RUN, RECOVERY)[0]
    require(len(command) <= 260, "Windows runs no longer command at sign-in")
    require(subprocess.run(command, env=machine.env, timeout=60).returncode == 0, "Recovery failed")
    machine.settled(new, "after a cut before the new version was there")

    # Velopack lists a version last, once its program is complete and has run.
    machine.cut(a, lambda: smoke.value(UNINSTALL, "DisplayVersion")[0] == old.split("-")[0],
                "after the new version was there")
    # The person opens BouBou before anything else has run.
    require(smoke.start(machine.exe, machine.env).wait(timeout=20) == 0, "The new version must step aside")
    smoke.wait(lambda: not machine.previous.exists(), "BouBou to finish the switch", 60)
    smoke.wait(lambda: smoke.value(smoke.RUN, RECOVERY) is None, "the recovery to end")
    machine.settled(new, "after a cut with the new version there", background=False)

    # Cut off after the switch, and BouBou itself started first at the next sign-in.
    window = machine.owner()
    smoke.restore(smoke.RUN, RECOVERY, (command, winreg.REG_SZ))
    require(subprocess.run([a, "--recover"], env=machine.env, timeout=60).returncode == 0, "Recovery failed")
    machine.settled(new, "after a cut that came after the switch", background=False)
    require(machine.owner() == window, "Recovery restarted BouBou")
    machine.quit()


def main():
    local = known_folder(LOCAL_APP_DATA)
    require(not (local / PACKAGE).exists(), "BouBou is already installed here")
    require(not smoke.user32.FindWindowW(smoke.CLASS, None), "BouBou already runs here")
    settings = [(smoke.RUN, "BouBou"), (smoke.RUN, RECOVERY), (smoke.OWN, smoke.OFFERED)]
    saved = [smoke.value(*setting) for setting in settings]
    # Setup moves the installed version into the data folder, so both are on one volume.
    with TemporaryDirectory(prefix="bp-", dir=os.environ["RUNNER_TEMP"]) as scratch, \
            TemporaryDirectory(prefix="boubou-setup-", dir=local, ignore_cleanup_errors=True) as data:
        setups = build(Path(scratch).resolve())
        machine = Machine(Path(data))
        try:
            check(machine, *setups, Path(data) / "game")
        finally:
            smoke.end_launched()
            subprocess.run(["taskkill", "/F", "/IM", APP], capture_output=True)
            if (update := machine.root / "Update.exe").exists():
                subprocess.run([update, "--uninstall", "--silent"], env=machine.env, timeout=90)
            for setting, value in zip(settings, saved):
                smoke.restore(*setting, value)
    print("BouBou Setup installed, updated, left a game alone, and brought the version before back.")


if __name__ == "__main__":
    main()
