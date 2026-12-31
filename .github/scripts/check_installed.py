"""Observe the installed copy from a user's account, independently of the build directory."""

import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import sys
import time

from release_store import digest

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tests/smoke"))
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
        paths = [*paths, HOME / ".local/bin/boubou"]
    for path in [DATA, *paths]:
        require(not os.path.lexists(path), f"Expected a fresh account, found {path.name}")
    require(not os.getenv("BOUBOU_HOME") and not shutil.which("boubou"), "Pre-existing BouBou configuration")
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 2682))


def command(terminal):
    if WINDOWS:
        cli = DATA / "bin/boubou.exe"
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
        shell = ["/bin/zsh" if MAC else "/bin/bash", "-lc", "command -v boubou"]
    found = subprocess.check_output(shell, text=True, timeout=20).strip().splitlines()[-1]
    require(cli.samefile(found), "A new terminal did not resolve the installed command")
    return Path(found)


def observe(cli):
    """Return the installation fields consumed by release_checks.verify. Never print the key."""
    deadline = time.monotonic() + 60
    certificate = DATA / "serve" / api.CERTIFICATE
    while True:
        try:
            before = digest(certificate)
            (DATA / "serve/key").stat()
            if WINDOWS:
                from check_windows_host import local_client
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
    require(before == digest(certificate), "Service identity changed during the API check")
    if MAC:
        app, = (p for p in MAC_APPS if p.is_dir())
        subprocess.run(["pgrep", "-f", str(app / "Contents/MacOS/BouBou")], stdout=subprocess.DEVNULL, check=True)
    return dict(version=subprocess.check_output([cli, "--version"], text=True, timeout=20).strip(),
                release=json.loads((DATA / "release.json").read_bytes()),
                certificate_sha256=before)
