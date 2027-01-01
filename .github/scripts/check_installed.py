"""Observe the installed copy from a user's account, independently of the build directory."""

import json
import os
from pathlib import Path
import re
import shutil
import socket
import subprocess
import sys
import time

from release_store import digest

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tests/smoke"))
sys.path.insert(0, str(ROOT / "desktop/packaging"))
import commands
import smoke_transcription_api as api
from smoke_transcription_api import require

WINDOWS = sys.platform == "win32"
MAC = sys.platform == "darwin"
HOME = Path.home()
DATA = Path(os.environ["LOCALAPPDATA"]) / "BouBou" if WINDOWS else HOME / ".boubou"
MAC_APPS = [base / "Applications/BouBou.app" for base in (HOME, Path("/"))]
LINUX_APP = HOME / ".local/opt/boubou"


def require_clean():
    paths = [DATA.parent / "BouBouApp"] if WINDOWS else MAC_APPS if MAC else [LINUX_APP]
    if not WINDOWS:
        paths = [*paths, HOME / ".local/bin/boubou", HOME / "bin/boubou"]
    for path in [DATA, *paths]:
        require(not os.path.lexists(path), f"Expected a fresh account, found {path.name}")
    require(not os.getenv("BOUBOU_HOME") and not shutil.which("boubou"), "Pre-existing BouBou configuration")
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 2682))


def command(terminal):
    if WINDOWS:
        cli = DATA / "bin/boubou.exe"
        require(digest(cli) == digest(DATA.parent / "BouBouApp/current/boubou-launcher.exe"),
                "The registered command does not match the installed launcher")
        # An already running shell cannot receive the Environment change notification.
        shell = ["powershell.exe", "-NoProfile", "-NonInteractive", "-Command",
                 "$env:Path += ';' + [Environment]::GetEnvironmentVariable('Path','User'); "
                 "(Get-Command boubou -ErrorAction Stop).Source"]
    else:
        if MAC:
            app, = (p for p in MAC_APPS if p.is_dir())
            cli = app / "Contents/MacOS/boubou-cli"
            if not terminal:  # The graphical install need not edit a shell profile.
                return cli
        else:
            cli = LINUX_APP / "boubou"
        shell = ["/bin/zsh", "-lc"] if MAC else ["/bin/bash", "-ic"]
        shell.append("command -v boubou")
    found = subprocess.check_output(shell, text=True, timeout=20).strip().splitlines()[-1]
    if cli.samefile(found):
        return Path(found)
    # A fresh shell may find the shared command before the personal bin.
    # Check the file itself before exercising it. Keep the real path for restart.
    launcher = Path(found)
    require(not WINDOWS and found == commands.SYSTEM_COMMAND and not launcher.is_symlink()
            and launcher.is_file() and launcher.read_bytes() == commands.launcher(MAC).encode(),
            "A new terminal resolved an unexpected launcher")
    require(subprocess.check_output([launcher, "--version"], timeout=20)
            == subprocess.check_output([cli, "--version"], timeout=20), "Wrong launcher version")
    return cli


def observe(cli, *, headless, before_run=True):
    """Return the installation fields consumed by release_checks.verify. Never print the key."""
    deadline = time.monotonic() + 60
    certificate = DATA / "serve" / api.CERTIFICATE
    discovery = DATA / "serve/connection.json"
    while True:
        try:
            record = json.loads(discovery.read_bytes())
            require(re.fullmatch("[0-9a-f]{32}", record.pop("listener", "")) and record == {
                "version": 1, "url": "https://127.0.0.1:2682", "certificate": api.CERTIFICATE,
                "key": "key", "default_serve": True,
            }, "Unexpected local service record")
            before = digest(certificate)
            if WINDOWS:
                from check_windows_host import check_acl, local_client
                check_acl(discovery)
                client = local_client(DATA, 2682)
            else:
                client = api.Client(DATA, 2682, api.private_key(DATA))
            api.json_response(client, "GET", "/v1/capabilities", 401, timeout=5)
            caps = api.json_response(client, "GET", "/v1/capabilities", 200, timeout=5)
            break
        except (ConnectionRefusedError, FileNotFoundError):
            if time.monotonic() >= deadline:
                raise
            time.sleep(0.25)
    require(caps.get("service") == "boubou" and caps.get("api_version") == 3, "Unexpected local API")
    # A Linux error dialog has the same title as the panel. Only attached controls can approve downloads.
    action = "check" if headless else "prepare"
    require(caps.get(action) == f"/v1/models/{action}", f"Missing model {action} route")
    require(before == digest(certificate), "Service identity changed during the API check")
    if before_run:
        require(not subprocess.check_output([cli, "list", "--pins"], timeout=20).strip(), "Unexpected model pins")
        require(not (DATA / "models/hub").exists(), "First launch downloaded models")
    if MAC:
        app, = (p for p in MAC_APPS if p.is_dir())
        program = re.escape(str(app / "Contents/MacOS/BouBou"))
        subprocess.run(["pgrep", "-f", f"^{program}( |$)"], stdout=subprocess.DEVNULL, check=True)
    return dict(version=subprocess.check_output([cli, "--version"], text=True, timeout=20).strip(),
                release=json.loads((DATA / "release.json").read_bytes()),
                certificate_sha256=before)
