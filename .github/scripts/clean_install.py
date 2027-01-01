"""Install one development build on a fresh GitHub VM. No release credentials or artifacts.

The app route installs an earlier version, then lets it update itself to this one."""

import argparse
from contextlib import chdir
import json
import os
from pathlib import Path
import re
import shutil
import signal
import subprocess
import sys
from tempfile import TemporaryDirectory
import time
import tomllib

import check_installed as installed
import smoke_speech_api as speech
from release_offer import canonical, encode, sha256, url
from release_store import digest
from smoke_transcription_api import require
from test_release_offer import keys

ROOT = Path(__file__).resolve().parents[2]
PACKAGING = ROOT / "desktop/packaging"
VERSION = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["package"]["version"]
# Mac build numbers order only betas before their release.
EARLIER = f"{VERSION}-beta.1"


def run(*args, **kwargs):
    subprocess.run(args, check=True, **kwargs)


def windows(work, route):
    sys.path.insert(0, str(PACKAGING / "windows"))
    import stage

    target = "x86_64-pc-windows-msvc"
    folder = ROOT / "target" / target / "debug"
    workers = work / "workers"
    tool = PACKAGING / "windows/runtime.py"
    # The terminal route runs real speech. Use optimized workers with the development Setup.
    run(sys.executable, "-B", tool, "build", workers, *(["--release"] if route == "terminal" else []))
    run(sys.executable, "-B", tool, "receipt", workers / "tree", "--unsigned")
    os.environ["BOUBOU_WINDOWS_WORKERS_SHA256"] = digest(workers / "tree/BUILD.json")
    cargo = ["cargo", "build", "--locked", "--target", target]
    run(*cargo, "--bin", "boubou", "--bin", "boubou-desktop", "--bin", "boubou-launcher")
    stage.build(folder, work, workers / "tree")
    os.environ["BOUBOU_VELOPACK_SETUP"] = str(work / "pack" / stage.SETUP)
    run(*cargo, "--bin", "boubou-setup")
    setup = work / "BouBou-Setup.exe"
    shutil.copyfile(folder / "boubou-setup.exe", setup)
    stage.require_clean_start(setup)
    return "windows-x64", setup, digest(setup)


def build(work, route):
    os.environ["GGML_NATIVE"] = "OFF"
    if installed.WINDOWS:
        return windows(work, route)
    # Keep the real stagers, but compile in the debug-only local offer source.
    os.environ.update(CARGO_PROFILE_RELEASE_DEBUG_ASSERTIONS="true", CARGO_PROFILE_RELEASE_LTO="off",
                      CARGO_PROFILE_RELEASE_OPT_LEVEL="1")
    run("cargo", "fetch", "--locked")
    if installed.MAC:
        run(sys.executable, "-B", PACKAGING / "macos/stage.py", work)
        run(sys.executable, "-B", PACKAGING / "macos/package.py", work / "BouBou.app", work / "image", "--ad-hoc")
        image = (work / "image/BouBou-local.dmg").rename(work / "BouBou.dmg")
        return "macos-arm64", image, digest(work / "BouBou.app/Contents/MacOS/BouBou")
    run(sys.executable, "-B", PACKAGING / "linux/stage.py", work)
    archive = work / "BouBou-linux-x64.tar.gz"
    if route in ("deb", "rpm"):
        run(sys.executable, "-B", PACKAGING / "linux/wrappers.py", work / "BouBou", work)
        archive = work / f"BouBou-linux-x64.{route}"
    return "linux-x64", archive, digest(work / "BouBou/inventory.json")


def build_earlier(work):
    """Reuse the same dependency build on this disposable checkout."""
    sys.path.insert(0, str(PACKAGING / "windows"))
    import pair

    originals = {path: path.read_bytes() for path in (ROOT / "Cargo.toml", ROOT / "Cargo.lock")}
    output = work / "earlier"
    output.mkdir()
    try:
        pair.set_fixture_version(ROOT, *(data.decode() for data in originals.values()), EARLIER)
        return build(output, "app")
    finally:
        for path, data in originals.items():
            path.write_bytes(data)


def offers(work, route):
    """Build and sign each version in order, while OpenSSL is on PATH. Only `stable.json` is ever offered."""
    private, public = keys()
    os.environ.update(BOUBOU_RELEASE_KEY=public, BOUBOU_TEST_OFFER=str(work / "stable.json"))
    builds = [(EARLIER, *build_earlier(work))] if route == "app" else []
    builds.append((VERSION, *build(work, route)))
    releases = []
    for sequence, (version, target, package, payload) in enumerate(builds, 1):
        artifact = dict(url=url(target, version), size=package.stat().st_size, sha256=digest(package),
                        payload_sha256=payload)
        signed = canonical(dict(sequence=sequence, version=version, artifacts={target: artifact}, withdrawn=[]))
        # OpenSSL on Windows has no /dev/stdin key file. Keep this one-use fixture key out of the build.
        with TemporaryDirectory(dir=work) as scratch:
            key, message = Path(scratch) / "key", Path(scratch) / "message"
            key.write_bytes(private)
            message.write_bytes(signed)
            signature = subprocess.check_output(["openssl", "pkeyutl", "-sign", "-rawin", "-inkey", key,
                                                 "-in", message])
        record = work / f"offer-{sequence}.json"
        record.write_bytes(canonical(dict(signed=encode(signed), signature=encode(signature))))
        releases.append((version, package, record, [sequence, sha256(signed)]))
    return releases


def install(package, route, record):
    silent = route == "terminal"
    if installed.WINDOWS:
        if silent:
            run("powershell.exe", "-NoProfile", "-NonInteractive", "-Command",
                "$p = Start-Process -FilePath $env:SETUP -ArgumentList '--silent' -PassThru;"
                "$null = $p.Handle; $p.WaitForExit(); exit $p.ExitCode",
                env=dict(os.environ, SETUP=str(package)), timeout=180)
        else:
            run(package, timeout=180)
        import check_windows_desktop as tray
        window = tray.wait(lambda: tray.user32.FindWindowW(tray.CLASS, None), "the installed tray owner")
        tray.wait(lambda: tray.icon(window, tray.NIM_MODIFY), "the installed tray icon")
    elif installed.MAC:
        mount = Path.cwd() / "mounted"
        mount.mkdir(exist_ok=True)
        run("hdiutil", "attach", "-quiet", "-readonly", "-nobrowse", "-noautoopen", "-mountpoint", mount, package)
        try:
            app = mount / "BouBou.app"
            run("codesign", "--verify", "--deep", "--strict", app)
            if silent:
                run("/bin/zsh", "-c", '"$1" --install --silent', "install", app / "Contents/MacOS/BouBou", timeout=180)
            else:
                run("open", "-n", "-W", app, timeout=180)
        finally:
            run("hdiutil", "detach", "-quiet", "-force", mount, timeout=30)
    elif silent:
        # Serve local downloads to the generated command. Let curl probe the real installed service.
        sys.path.insert(0, str(ROOT / "tests/unit"))
        from test_install_commands import CURL, program
        import commands
        artifact = dict(url=f"https://dl.runboubou.com/linux/{VERSION}/{package.name}",
                        size=package.stat().st_size, sha256=digest(package))
        offer = dict(version=VERSION, artifacts={target: artifact for target in ("linux-x64", "macos-arm64", "windows-x64")})
        hosted = commands.downloads(offer, digest(record))
        line = hosted["commands"]["linux-x64"]
        (Path.cwd() / "install.sh").write_text(hosted["scripts"]["install.sh"])
        program(Path.cwd() / "curl", '#!/bin/sh\ncase "$*" in *--cacert*) exec /usr/bin/curl "$@";; '
                '*https://runboubou.com/install.sh) cat install.sh; exit;; esac\n' + CURL)
        # This shell did not search the personal bin when the installation started.
        run("/bin/bash", "-o", "pipefail", "-c",
            line + f' && v=$(boubou --version) && test "$v" = "boubou {VERSION}" && boubou run --help', timeout=180,
            env=dict(os.environ, PATH=f"{Path.cwd()}:{os.environ['PATH']}", CHANNEL=record.read_text(), DOWNLOAD=str(package)))
        require(Path(commands.SYSTEM_COMMAND).read_bytes() == commands.launcher(False).encode(),
                "Unexpected system command")
    else:
        if route == "app":
            run("tar", "-xzf", package)
            command = [Path.cwd() / "BouBou/BouBou"]
        else:
            run("sudo", "dpkg" if route == "deb" else "rpm", "-i", package)
            command = ["gtk-launch", "com.runboubou.boubou-installer"]
        subprocess.Popen(command, stdin=subprocess.DEVNULL)
        wait_panel()


def wait_panel():
    # Linux advertises interactive approval only after the panel attaches.
    run("xdotool", "search", "--sync", "--onlyvisible", "--name", "^BouBou$", timeout=180)


def wait(ready, what):
    deadline = time.monotonic() + 180
    while not ready():
        require(time.monotonic() < deadline, f"Timed out waiting for {what}")
        time.sleep(0.25)


def restart(cli, offer=None):
    """Reopen the installed app and wait for a fresh listener."""
    if installed.WINDOWS:
        import check_windows_desktop as tray
        window = tray.wait(lambda: tray.user32.FindWindowW(tray.CLASS, None), "the tray owner")
        tray.user32.PostMessageW(window, tray.WM_CLOSE, 0, 0)
        # A launch waits for the closing owner to release its lock.
        wait(lambda: not tray.user32.FindWindowW(tray.CLASS, None), "BouBou to quit")
        command = [installed.DATA.parent / "BouBouApp/current/boubou-desktop.exe"]
    else:
        program = cli.with_name("BouBou") if installed.MAC else installed.LINUX_APP / "boubou"
        running = ["pgrep", "-f", f"^{re.escape(str(program))}( |$)"]
        if installed.MAC:
            pid, = subprocess.check_output(running, text=True).split()
            if offer:
                # The first-launch menu can keep AppKit tracking indefinitely
                # on an unattended VM. Interrupt this idle fixture before staging.
                os.kill(int(pid), signal.SIGTERM)
            else:
                # After staging, require a normal AppKit quit from the background.
                quit_app = ('ObjC.import("AppKit"); '
                            f'$.NSRunningApplication.runningApplicationWithProcessIdentifier({int(pid)}).terminate')
                accepted = subprocess.check_output(["osascript", "-l", "JavaScript", "-e", quit_app],
                                                   text=True, timeout=30)
                require(accepted.strip() == "true", "AppKit declined the quit request")
            command = ["open", "-g", cli.parents[2], "--args", "--background"]
        else:
            run(program, "--stop", timeout=60)
            command = [program, "--panel"]
        wait(lambda: subprocess.run(running, stdout=subprocess.DEVNULL).returncode == 1, "BouBou to quit")
    # Each service start replaces this record. Polling the CLI instead could block the replacement.
    if offer:
        offer.rename(offer.with_name("stable.json"))
    connection = installed.DATA / "serve/connection.json"
    before = json.loads(connection.read_bytes())["listener"]
    subprocess.Popen(command, stdin=None if installed.WINDOWS else subprocess.DEVNULL)
    wait(lambda: json.loads(connection.read_bytes())["listener"] != before, "the reopened service")
    if sys.platform == "linux":
        wait_panel()


def update(cli, first, release):
    """The running app only stages the next version. The launch after that installs it."""
    version, package, record, expected = release
    restart(cli, record)
    staged = installed.DATA / ("update" + "".join(package.suffixes))
    wait(staged.exists, "the verified update")
    require(digest(staged) == digest(package), "The staged update differs from the offered package")
    require(installed.observe(cli, headless=False)["version"] == f"boubou {EARLIER}", "Replaced a running app")
    restart(cli)
    result = installed.observe(installed.command(False), headless=False)
    require(result == dict(first, version=f"boubou {version}", release=expected), "Wrong version, release or identity")
    print(f"{sys.platform} app: updated {EARLIER} to {version} with the same service identity")
    return result


def voice_sample(cli, folder, *, offline):
    """Run the public example and verify the audio and the model files it actually used."""
    args = [cli, "run", speech.POCKET, "The first boat leaves at sunrise."]
    if offline:
        args.append("--offline")
    started = time.monotonic()
    output = subprocess.check_output(args, cwd=folder, timeout=300, encoding="utf-8")
    elapsed = time.monotonic() - started
    path = folder / ("boubou-2.wav" if offline else "boubou.wav")
    require(Path(output.strip()).samefile(path), "Unexpected voice output")
    speech.check_audio(path.read_bytes())
    print(f"{'Offline' if offline else 'First'} speech in {elapsed:.2f}s, {path.stat().st_size} WAV bytes")
    if installed.WINDOWS:
        from check_windows_host import inventory
    else:
        from smoke_transcription_api import inventory
    return inventory(installed.DATA)


def main(route):
    require(os.environ.get("RUNNER_ENVIRONMENT") == "github-hosted" and os.getenv("GITHUB_ACTIONS") == "true",
            "Run only on a disposable GitHub-hosted machine")
    require("BOUBOU_SETUP_FIXTURE" not in os.environ, "The setup fixture would bypass release checks")
    installed.require_clean()
    work = Path(os.environ["RUNNER_TEMP"]) / "clean-install"
    work.mkdir()
    releases = offers(work, route)
    version, package, record, expected = releases[0]
    stable = record.rename(work / "stable.json")
    download = work / "Download 下载"
    download.mkdir()
    package = package.rename(download / package.name)
    (ROOT / "target").rename(work / "build")
    for name in list(os.environ):
        if name.startswith(("BOUBOU_", "CARGO_", "RUST", "PYTHON")):
            del os.environ[name]
    if installed.WINDOWS:
        os.environ["PATH"] = os.path.expandvars(r"%SystemRoot%\System32;%SystemRoot%;%SystemRoot%\System32\WindowsPowerShell\v1.0")
    else:
        os.environ.pop("ZDOTDIR", None)
        os.environ.update(PATH="/usr/bin:/bin:/usr/sbin:/sbin:/usr/local/bin", SHELL="/bin/zsh" if installed.MAC else "/bin/bash")
    installed.require_clean()
    started = time.monotonic()
    with chdir(download):
        install(package, route, stable)
    print(f"{package.stat().st_size} package bytes, local installation in {time.monotonic() - started:.2f}s")
    cli = installed.command(route == "terminal")
    stable.unlink()  # Observe the installed service with no offer.
    headless = sys.platform == "linux" and route == "terminal"
    if headless and subprocess.run(["systemctl", "--user", "show-environment"], stdout=subprocess.DEVNULL).returncode:
        subprocess.Popen([cli, "serve", "--headless"], stdin=subprocess.DEVNULL)
    result = installed.observe(cli, headless=headless)
    require(result["version"] == f"boubou {version}", "Wrong installed version")
    require(result["release"] == expected, "Wrong installed release")
    print(f"{sys.platform} {route}: installed {version}, CLI and authenticated HTTPS passed")
    if route == "terminal":
        files = voice_sample(cli, download, offline=False)
        require(len(files) == 3, "Expected just the Pocket voice files")
    if route == "app":
        result = update(cli, result, releases[1])
        package = releases[1][1]  # Repeat with the version now installed.

    # Check the second route in the same account only after the clean installation passed.
    # The headless Linux terminal job has no display for a subsequent graphical install.
    if route in ("app", "terminal") and not headless:
        saved = installed.DATA / "models" / "keep.test"
        saved.parent.mkdir(exist_ok=True)
        saved.write_bytes(b"keep")
        with chdir(download):
            install(package, "app" if route == "terminal" else "terminal", stable)
        current = installed.command(True)
        after = installed.observe(current, headless=False, before_run=route != "terminal")
        require(cli.samefile(current) and after == result,
                "Switching installation methods changed the CLI, release or local service identity")
        require(saved.read_bytes() == b"keep", "Reinstall removed existing model data")
        print(f"{sys.platform} {route}: verified the alternate route in the same account")

    if route == "terminal":
        require(voice_sample(cli, download, offline=True) == files, "Model files changed after first use")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("route", choices=["app", "terminal", "deb", "rpm"])
    main(parser.parse_args().route)
