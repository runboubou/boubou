"""Install one development build on a fresh GitHub VM. No release credentials or artifacts."""

import argparse
from contextlib import chdir
import os
from pathlib import Path
import shutil
import subprocess
import sys
from tempfile import TemporaryDirectory
import tomllib

import check_installed as installed
from release_offer import canonical, encode, sha256
from release_store import digest
from smoke_transcription_api import require
from test_release_offer import keys

ROOT = Path(__file__).resolve().parents[2]
PACKAGING = ROOT / "desktop/packaging"
VERSION = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["package"]["version"]


def run(*args, **kwargs):
    subprocess.run(args, check=True, **kwargs)


def windows(work):
    sys.path.insert(0, str(PACKAGING / "windows"))
    import stage

    target = "x86_64-pc-windows-msvc"
    folder = ROOT / "target" / target / "debug"
    workers = work / "workers"
    tool = PACKAGING / "windows/runtime.py"
    run(sys.executable, "-B", tool, "build", workers)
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
        return windows(work)
    # Keep the real stagers, but compile in the debug-only local offer source.
    os.environ.update(CARGO_PROFILE_RELEASE_DEBUG_ASSERTIONS="true", CARGO_PROFILE_RELEASE_LTO="off",
                      CARGO_PROFILE_RELEASE_OPT_LEVEL="1")
    run("cargo", "fetch", "--locked")
    if installed.MAC:
        run(sys.executable, "-B", PACKAGING / "macos/stage.py", work)
        run(sys.executable, "-B", PACKAGING / "macos/package.py", work / "BouBou.app", work / "image", "--ad-hoc")
        return "macos-arm64", work / "image/BouBou-local.dmg", digest(work / "BouBou.app/Contents/MacOS/BouBou")
    run(sys.executable, "-B", PACKAGING / "linux/stage.py", work)
    archive = work / "BouBou-linux-x64.tar.gz"
    if route in ("deb", "rpm"):
        run(sys.executable, "-B", PACKAGING / "linux/wrappers.py", work / "BouBou", work)
        archive = work / f"BouBou-linux-x64.{route}"
    return "linux-x64", archive, digest(work / "BouBou/inventory.json")


def offer(work, route):
    private, public = keys()
    record = work / "stable.json"
    os.environ.update(BOUBOU_RELEASE_KEY=public, BOUBOU_TEST_OFFER=str(record))
    target, package, payload = build(work, route)
    artifact = dict(sha256=digest(package), payload_sha256=payload)
    signed = canonical(dict(sequence=1, version=VERSION, artifacts={target: artifact}, withdrawn=[]))
    # OpenSSL on Windows has no /dev/stdin key file. Keep this one-use fixture key out of the build.
    with TemporaryDirectory(dir=work) as scratch:
        key, message = Path(scratch) / "key", Path(scratch) / "message"
        key.write_bytes(private)
        message.write_bytes(signed)
        signature = subprocess.check_output(["openssl", "pkeyutl", "-sign", "-rawin", "-inkey", key, "-in", message])
    record.write_bytes(canonical(dict(signed=encode(signed), signature=encode(signature))))
    return package, record, sha256(signed)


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
        mount.mkdir()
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
        line = commands.command("linux-x64", VERSION, artifact, digest(record))
        program(Path.cwd() / "curl", '#!/bin/sh\ncase "$*" in *--cacert*) exec /usr/bin/curl "$@";; esac\n' + CURL)
        run("/bin/bash", "-c", line + ' && boubou --version', timeout=180,
            env=dict(os.environ, PATH=f"{Path.cwd()}:{os.environ['PATH']}", CHANNEL=record.read_text(), DOWNLOAD=str(package)))
    else:
        if route == "app":
            run("tar", "-xzf", package)
            command = [Path.cwd() / "BouBou/BouBou"]
        else:
            run("sudo", "dpkg" if route == "deb" else "rpm", "-i", package)
            command = ["gtk-launch", "com.runboubou.boubou-installer"]
        subprocess.Popen(command, stdin=subprocess.DEVNULL)
        run("xdotool", "search", "--sync", "--onlyvisible", "--name", "^BouBou$", timeout=180)


def main(route):
    require(os.environ.get("RUNNER_ENVIRONMENT") == "github-hosted" and os.getenv("GITHUB_ACTIONS") == "true",
            "Run only on a disposable GitHub-hosted machine")
    require("BOUBOU_SETUP_FIXTURE" not in os.environ, "The setup fixture would bypass release checks")
    installed.require_clean()
    work = Path(os.environ["RUNNER_TEMP"]) / "clean-install"
    work.mkdir()
    package, record, expected = offer(work, route)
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
        os.environ.update(PATH="/usr/bin:/bin:/usr/sbin:/sbin", SHELL="/bin/zsh" if installed.MAC else "/bin/bash")
    installed.require_clean()
    with chdir(download):
        install(package, route, record)
    cli = installed.command(route == "terminal")
    record.unlink()  # A working installation must not need the offer again.
    headless = sys.platform == "linux" and route == "terminal"
    if headless and subprocess.run(["systemctl", "--user", "show-environment"], stdout=subprocess.DEVNULL).returncode:
        subprocess.Popen([cli, "serve", "--headless"], stdin=subprocess.DEVNULL)
    result = installed.observe(cli, headless=headless)
    require(result["version"] == f"boubou {VERSION}", "Wrong installed version")
    require(result["release"] == [1, expected], "Wrong installed release")
    print(f"{sys.platform} {route}: installed {VERSION}, CLI and authenticated HTTPS passed")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("route", choices=["app", "terminal", "deb", "rpm"])
    main(parser.parse_args().route)
