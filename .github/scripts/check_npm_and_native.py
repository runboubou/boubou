"""Run the commands of docs/native.md on Linux with npm's published BouBou and a native archive in both orders.

check_npm_and_native.py DIST, the folder that build-macos.py filled. Everything stays in a temporary home.
The models and the voice runner are small stand-ins, so this shows that files are shared, not that speech works.
"""

import json
import math
import os
from pathlib import Path
import re
import shutil
import struct
import subprocess
import sys
import tarfile
import tempfile
import textwrap
import wave

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "packaging/qwen"))
from build_runner import digest, tree_digest
import smoke_native_cli as native_cli
import smoke_speech_api as pocket
from smoke_transcription_api import json_response, require, service

GUIDE = (ROOT / "docs/native.md").read_text()
VERSION = json.loads((ROOT / "packaging/package.json").read_text())["version"]
OLD_NPM = "0.1.0-beta.21"  # Any published version older than the newest one.
# Answers Boubou's question whether the runner is ready, as the runner in src/modular/chat.rs's tests does.
RUNNER = f"""#!{sys.executable} -IB
import os, socket
with os.fdopen(int(os.environ.pop("BOUBOU_RUNNER_FD")), "rb") as pipe:
    pipe.read()
listener = socket.socket(fileno=int(os.environ.pop("BOUBOU_RUNNER_SOCKET")))
listener.listen()
while True:
    with listener.accept()[0] as peer:
        request = b""
        while not request.endswith(b"\\r\\n\\r\\n") and (part := peer.recv(1024)):
            request += part
        peer.sendall(b"HTTP/1.1 415 Unsupported Media Type\\r\\n\\r\\n")
"""


def commands(heading, number, version=VERSION):
    """One of the command blocks below a heading of the guide."""
    section = re.search(rf"^## {heading}\n(.*?)(?=^## |\Z)", GUIDE, re.M | re.S)[1]
    blocks = re.findall(r"^( *)```sh\n(.*?)^\1```$", section, re.M | re.S)
    return textwrap.dedent(blocks[number - 1][1]).replace("VERSION", version)


class Home:
    """A person's home folder, with npm's global folder in it."""

    def __init__(self, folder):
        self.path = folder
        self.npm, self.native = folder / "npm", folder / ".local/opt"
        folder.mkdir()
        (folder / ".bashrc").touch()
        self.env = {"HOME": str(folder), "PATH": f"{self.npm}/bin:{os.environ['PATH']}",
                    "npm_config_prefix": str(self.npm), "npm_config_cache": str(folder.parent / "npm-cache"),
                    "npm_config_update_notifier": "false", "BOUBOU_NO_UPDATE_CHECK": "1"}

    def run(self, text):
        """What the commands print in a new terminal, which reads ~/.bashrc."""
        result = subprocess.run(["bash", "-c", f"set -e\n. ~/.bashrc\n{text}"], cwd=self.path, env=self.env, text=True,
                                stdin=subprocess.DEVNULL, stdout=subprocess.PIPE)
        require(result.returncode == 0, f"failed with exit status {result.returncode}:\n{text}")
        return result.stdout

    def runs(self, copy, version):
        """The guide's commands name this copy first, and it starts."""
        lines = self.run(commands("See which copy runs", 1)).splitlines()
        path = {"npm": self.npm / "bin/boubou", "native": self.native / "boubou/boubou"}[copy]
        require(lines[0] == f"boubou is {path}", f"expected the {copy} copy, found {lines[0]}")
        require(lines[-1] == f"boubou {version}", f"expected version {version}, found {lines[-1]}")
        require("kokoro:82m" in self.run("boubou list").splitlines(), f"the {copy} copy lists no models")

    def install_native(self, archive, version=VERSION):
        """Steps 2 and 3. check_release_notes.sh covers step 1."""
        with tarfile.open(archive) as tar:
            tar.extractall(self.path, filter="data")
        if version != VERSION:  # A stand-in for a newer archive.
            (self.path / f"boubou-{VERSION}-linux-x64").rename(self.path / f"boubou-{version}-linux-x64")
        self.run(commands("Install the native copy", 1, version))
        if not (self.path / ".bashrc").read_text():
            self.run(commands("Install the native copy", 2))


def npm_first(home, archive):
    home.run(f"npm install --global boubou@{OLD_NPM}")
    home.runs("npm", OLD_NPM)
    npm = tree_digest(home.npm)
    home.install_native(archive)
    home.runs("native", VERSION)
    require(home.run(commands("Replace npx in scripts", 1)) == home.run("boubou list"), "the full path runs another copy")
    home.install_native(archive, "9.9.9")
    require(home.native.joinpath("boubou").resolve().name == "boubou-9.9.9-linux-x64", "the update is not in use")
    home.run(commands("Go back", 1))
    require(home.native.joinpath("boubou").resolve().name == f"boubou-{VERSION}-linux-x64", "the old version is not in use")
    require(tree_digest(home.npm) == npm, "the native copy changed npm's files")

    native, updates = tree_digest(home.native), home.path / ".cache/boubou/npm"
    # npm's launcher keeps its updates in the cache folder that both copies share.
    updated = home.run(f"env -u BOUBOU_NO_UPDATE_CHECK {home.npm}/bin/boubou --version").split()[-1]
    require(updated != OLD_NPM and (updates / "versions" / updated / "node_modules/boubou").is_dir(),
            f"npm's launcher did not update itself. The one of {OLD_NPM} cannot do it with npm 12")
    home.run(commands("Go back", 2))
    require(tree_digest(home.npm) != npm, "npm did not update")
    home.runs("native", VERSION)
    home.run(commands("Remove a copy", 2))
    require(not (home.npm / "bin/boubou").is_symlink() and not updates.exists(), "npm's copy is still there")
    home.runs("native", VERSION)
    require(tree_digest(home.native) == native, "npm changed the native copy's files")


def native_first(home, archive):
    home.install_native(archive)
    native = tree_digest(home.native)
    home.run(commands("Go back", 2))
    home.runs("native", VERSION)
    require(tree_digest(home.native) == native, "npm changed the native copy's files")
    npm = tree_digest(home.npm)
    (home.path / ".bashrc").write_text("")  # The guide says to delete the line.
    published = json.loads((home.npm / "lib/node_modules/boubou/package.json").read_text())["version"]
    home.runs("npm", published)
    home.run(commands("Remove a copy", 1))
    require(not any(home.native.iterdir()), "the native copy is still there")
    home.runs("npm", published)
    require(tree_digest(home.npm) == npm, "the native copy changed npm's files")


def same_output(copies, env, work):
    """Scripts read the same bytes and exit status from both copies of this version, however npm's was started."""
    (work / "voices").mkdir()
    with wave.open(str(work / "voices/mom.wav"), "wb") as wav:
        wav.setparams((1, 2, 16000, 0, "NONE", None))
        wav.writeframes(b"".join(struct.pack("<h", int(8000 * math.sin(i / 12))) for i in range(48000)))
    (work / "voices/mom.json").write_text('{"text": "Dinner is ready.", "language": "en"}')
    for args, status in ((["--version"], 0), (["list"], 0), (["voices", "--inspect", "mom", "--json"], 0),
                         (["voices", "--inspect", "nobody", "--json"], 1), (["no-such-command"], 2)):
        # The launcher sets BOUBOU_NPM from the folder that npm or npx put it in. Messages for people then name npx.
        npx, installed, native = [
            subprocess.run([copy, *args], env={**env, "BOUBOU_VOICES_DIR": str(work / "voices"), **source},
                           capture_output=True)
            for copy, source in ((copies[0], {"BOUBOU_NPM": "npx"}), (copies[0], {"BOUBOU_NPM": "global"}), (copies[1], {}))]
        require(native.returncode == status and bool(native.stdout) == (status == 0),
                f"unexpected result of {args}: {native}")
        require(all((r.returncode, r.stdout) == (native.returncode, native.stdout) for r in (npx, installed))
                and installed.stderr == native.stderr, f"the copies differ in {args}: {npx}, {installed}, {native}")


def stand_ins(work, packages):
    """Put small pinned files in the place of the runner and Pocket TTS in both packages. Returns the pins."""
    runner = work / "runner"
    (runner / "bin").mkdir(parents=True)
    (runner / "bin/python3").write_text(RUNNER)
    (runner / "bin/python3").chmod(0o755)
    archive = work / "runner.tar.gz"
    with tarfile.open(archive, "w:gz") as tar:
        tar.add(runner / "bin", "bin")
    model = work / "model"
    model.write_bytes(b"a stand-in for weights")
    # Nothing answers at these addresses, so a copy that does not reuse a file fails.
    runtime = {**json.loads((ROOT / "packaging/qwen/runner-linux-x64.json").read_text()), "entries": [],
               "url": "https://example.invalid/runner.tar.gz", "size": archive.stat().st_size,
               "sha256": digest(archive), "tree_sha256": tree_digest(runner)}
    models = [{"path": path, "url": "https://example.invalid/model", "size": model.stat().st_size,
               "sha256": digest(model), "profiles": [pocket.PROFILE], "components": ["tts"]}
              for path in sorted(pocket.EXPECTED)]
    for package in packages:
        (package / "qwen/runtime.json").write_text(json.dumps(runtime))
        (package / "qwen/models.json").write_text(json.dumps(models))
    return runtime, models


def shared_models(order, env, cache, work, runtime, models):
    """The first copy installs the downloaded files. The second one starts offline with the same files and key."""
    engine = cache / "qwen/runtimes" / runtime["sha256"]
    engine.mkdir(parents=True)
    shutil.copy(work / "runner.tar.gz", engine)
    for model in models:
        (cache / "qwen" / model["path"]).parent.mkdir(parents=True, exist_ok=True)
        shutil.copy(work / "model", cache / "qwen" / model["path"])
    seen = []
    for copy in order:
        with service(copy, cache, True, profile=pocket.PROFILE, api="speech", env=env, start_timeout=60) as (port, key):
            capabilities = json_response(port, "GET", "/v1/capabilities", 200, key)
        native_cli.check_installed_runner(cache, runtime)
        installed = (engine / "installed/bin/python3").stat()
        seen.append((key, capabilities, pocket.inventory(cache, pocket.selected_models(models)),
                     installed.st_ino, installed.st_mtime_ns))
    require(seen[0] == seen[1], "the second copy did not reuse the first one's files, key or answers")


def main(dist):
    require(pocket.candidate_platform() == "linux-x64", "this check requires x86-64 Linux")
    archive = dist / f"native/{native_cli.BUILD['native_name'](VERSION, 'linux-x64')}.tar.gz"
    with tempfile.TemporaryDirectory(prefix="boubou-both-") as temporary:
        work = Path(temporary).resolve()
        npm_first(Home(work / "npm-first"), archive)
        print("npm first, then native: installed, updated, went back and removed npm's copy", flush=True)
        native_first(Home(work / "native-first"), archive)
        print("Native first, then npm: installed, went back to npm and removed the native copy", flush=True)

        # Published versions up to 0.1.0-beta.22 cannot serve without an NVIDIA card, so npm's copy is this commit's.
        home = Home(work / "same-version")
        home.install_native(archive)
        subprocess.run(["npm", "install", "--prefix", home.npm, "--no-audit", "--no-fund",
                        dist / f"boubou-{VERSION}.tgz", dist / f"boubou-linux-x64-{VERSION}.tgz"],
                       env=home.env, check=True, stdout=subprocess.DEVNULL)
        copies = [home.npm / "node_modules/.bin/boubou", home.native / "boubou/boubou"]
        same_output(copies, home.env, work)
        print("Both copies of this version give scripts the same output", flush=True)
        pins = stand_ins(work, [home.npm / "node_modules/boubou-linux-x64", home.native / "boubou"])
        for name, order in (("npm-models", copies), ("native-models", copies[::-1])):
            shared_models(order, home.env, work / name, work, *pins)
        print("Each copy starts offline with the files that the other one installed", flush=True)


if __name__ == "__main__":
    main(Path(sys.argv[1]).resolve())
