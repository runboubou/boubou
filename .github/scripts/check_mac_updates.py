"""Prove what Sparkle does when it updates a tiny, ad hoc signed app from a feed on this Mac.

Only for a disposable Mac: it leaves preferences and caches of the test apps behind.
"""
import argparse
from contextlib import suppress
from datetime import datetime
import fcntl
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import platform
import plistlib
import re
import shutil
import signal
import subprocess
import sys
from tempfile import TemporaryDirectory
from threading import Thread
import time
import traceback
from xml.sax.saxutils import quoteattr

APP = Path(__file__).with_name("mac_update_app.m")
OLDER, A, B = "1.0", "1.1", "1.2"
SETTINGS = '{"voice": "calm"}'
TODAY = time.strftime("%a, %d %b %Y %H:%M:%S +0000", time.gmtime())
CHANNEL = "<sparkle:channel>beta</sparkle:channel>"
# Sparkle/SUErrors.h
NO_UPDATE, DOWNLOAD, VALIDATION, INSTALLATION, DOWNGRADE = 1001, 2001, 3002, 4005, 4006
# Seconds. A new version that is not ready by then counts as broken.
READY = 20
STEP = 90
WHOLE_RUN = 20 * 60
KEYS = """import CryptoKit
let key = Curve25519.Signing.PrivateKey()
print(key.rawRepresentation.base64EncodedString(), key.publicKey.rawRepresentation.base64EncodedString())
"""


class Finding(Exception):
    """Sparkle does not cover this, so BouBou would have to."""


def require(condition, message):
    if not condition:
        raise AssertionError(message)


def run(*command, **options):
    done = subprocess.run([str(part) for part in command], text=True, stdout=subprocess.PIPE,
                          stderr=subprocess.STDOUT, timeout=120, **options)
    require(done.returncode == 0, f"{Path(command[0]).name} failed with {done.returncode}: {done.stdout}")
    return done.stdout


def appcast(url, version, length, signature, channel="", date=TODAY):
    return f"""<?xml version="1.0" encoding="utf-8"?>
<rss version="2.0" xmlns:sparkle="http://www.andymatuschak.org/xml-namespaces/sparkle">
<channel>
<title>Update proof</title>
<item>
<title>{version}</title>
<pubDate>{date}</pubDate>
<sparkle:version>{version}</sparkle:version>
{channel}
<enclosure url={quoteattr(url)} length="{length}" type="application/octet-stream"
 sparkle:edSignature={quoteattr(signature)} />
</item>
</channel>
</rss>
"""


def altered(data):
    """The same length, with one other byte in the middle."""
    middle = len(data) // 2
    return data[:middle] + bytes([data[middle] ^ 1]) + data[middle + 1:]


def digest(folder):
    """Names, links, contents and what is executable."""
    total = hashlib.sha256()
    for path in sorted(folder.rglob("*")):
        if path.is_symlink():
            kind, content = "link", os.readlink(path).encode()
        elif path.is_dir():
            kind, content = "folder", b""
        else:
            kind, content = f"file {path.stat().st_mode & 0o111:o}", path.read_bytes()
        total.update(f"{kind} {path.relative_to(folder)} {len(content)}\n".encode() + content)
    return total.hexdigest()


def processes_in(listing, folder):
    """{pid: command} of the programs that run from this folder, from the output of ps."""
    found = {}
    for line in listing.splitlines():
        pid, _, command = line.strip().partition(" ")
        if command.lstrip().startswith(f"{folder}/"):
            found[int(pid)] = command.lstrip()
    return found


class Feed(ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self):
        super().__init__(("127.0.0.1", 0), Answer)
        self.files, self.requests, self.before_archive = {}, [], None
        Thread(target=self.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True).start()

    def url(self, path):
        return f"http://127.0.0.1:{self.server_port}{path}"

    def close(self):
        self.shutdown()
        self.server_close()


class Answer(BaseHTTPRequestHandler):
    timeout = 10

    def do_GET(self):
        self.server.requests.append(self.path)
        content = self.server.files.get(self.path)
        if content is None:
            self.send_error(404)
            return
        if self.path.endswith(".zip") and self.server.before_archive:
            hook, self.server.before_archive = self.server.before_archive, None
            hook()
        self.send_response(200)
        self.send_header("Content-Length", str(len(content)))
        self.send_header("Cache-Control", "no-store")
        self.end_headers()
        self.wfile.write(content)

    def log_message(self, *_):
        pass


class Case:
    """One installed app with its own bundle ID, feed and data."""

    def __init__(self, lab, name, info):
        self.lab, self.info = lab, info
        self.slug = re.sub("[^a-z0-9]+", "-", name.lower()).strip("-")
        self.id = f"dev.boubou.update-proof.{self.slug}"
        self.root = lab.root / self.slug
        self.state, self.apps = self.root / "state", self.root / "apps"
        self.app, self.previous = self.apps / "Proof.app", self.root / "previous.app"
        self.data = self.state / "data"
        self.seen, self.pid, self.link = 0, None, None
        (self.data / "models").mkdir(parents=True)
        (self.data / "settings.json").write_text(SETTINGS)
        (self.data / "models/voice.bin").write_bytes(os.urandom(1 << 20))
        self.data_digest = digest(self.data)

    def __enter__(self):
        self.feed = Feed()
        return self

    def __exit__(self, *_):
        self.disconnect()
        self.feed.close()
        if self.apps.exists():
            self.apps.chmod(0o755)
        for pid in self.processes():
            with suppress(ProcessLookupError):
                os.kill(pid, signal.SIGKILL)

    # Builds and feeds

    def build(self, version, **info):
        app = self.root / f"build-{version}" / "Proof.app"
        contents = app / "Contents"
        (contents / "MacOS").mkdir(parents=True)
        shutil.copy2(self.lab.program, contents / "MacOS/Proof")
        shutil.copytree(self.lab.sparkle / "Sparkle.framework", contents / "Frameworks/Sparkle.framework",
                        symlinks=True)
        settings = {
            "CFBundleIdentifier": self.id, "CFBundleName": "Proof", "CFBundleExecutable": "Proof",
            "CFBundlePackageType": "APPL", "CFBundleVersion": version, "CFBundleShortVersionString": version,
            "LSUIElement": True, "LSMinimumSystemVersion": "15.0", "ProofState": str(self.state),
            # The feed is plain HTTP on 127.0.0.1.
            "NSAppTransportSecurity": {"NSAllowsArbitraryLoads": True},
            "SUFeedURL": self.feed.url("/appcast.xml"), "SUPublicEDKey": self.lab.public,
            "SUEnableAutomaticChecks": False, "SUAllowsAutomaticUpdates": False, "SUAllowsPackageUpdates": False,
            "SUVerifyUpdateBeforeExtraction": True, "SURequireSignedFeed": True,
            # Never accept a feed after 20 days of bad signatures.
            "SUSignedFeedFailureExpirationInterval": 0, **self.info, **info,
        }
        settings = {key: value for key, value in settings.items() if value is not None}
        (contents / "Info.plist").write_bytes(plistlib.dumps(settings))
        run("codesign", "--force", "--sign", "-", app)
        return app

    def install(self):
        """Put A in place and build B."""
        old, self.new = self.build(A), self.build(B)
        self.old_digest, self.new_digest = digest(old), digest(self.new)
        shutil.copytree(old, self.app, symlinks=True)

    def publish(self, app=None, version=B, channel="", date=TODAY, alter_archive=False, alter_feed=False):
        app = app or self.new
        archive = app.with_suffix(".zip")
        if not archive.exists():
            run("ditto", "-c", "-k", "--sequesterRsrc", "--keepParent", app, archive)
        content = archive.read_bytes()
        feed = self.root / "appcast.xml"
        signature = self.lab.sign(archive)
        feed.write_text(appcast(self.feed.url("/Proof.zip"), version, len(content), signature, channel, date))
        self.lab.sign(feed)
        signed = feed.read_bytes()
        if alter_feed:  # Offers a beta to everyone.
            require(CHANNEL.encode() in signed, "The signed feed has no channel to remove")
            signed = signed.replace(CHANNEL.encode(), b"")
        self.feed.files = {"/appcast.xml": signed, "/Proof.zip": altered(content) if alter_archive else content}

    # Waiting

    def wait(self, reached, what, limit=STEP, pause=0.05):
        end = min(time.monotonic() + limit, self.lab.end)
        while not (value := reached()):
            require(time.monotonic() < end, f"Timed out waiting for {what}")
            time.sleep(pause)
        return value

    def events(self):
        with suppress(FileNotFoundError):
            lines = (self.state / "events.jsonl").read_text().split("\n")
            return [json.loads(line) for line in lines[:-1]]
        return []

    def next(self, *names):
        """The next event with one of these names. An update that ends unasked is an error, not a wait."""
        for event in self.events()[self.seen:]:
            self.seen += 1
            if event["event"] in names:
                if event["event"] == "ready":
                    self.pid = event["pid"]
                    require(event["settings"] == SETTINGS, "The app did not find its settings")
                return event
            require(event["event"] != "ended", f"Sparkle ended the update: {event}")
        return None

    def expect(self, *names, limit=STEP):
        return self.wait(lambda: self.next(*names), " or ".join(names), limit)

    # The app and Sparkle's processes

    def processes(self):
        return processes_in(run("ps", "-axww", "-o", "pid=", "-o", "command="), self.root)

    def end(self, pid):
        """End one of this case's own processes. False if it had already ended."""
        if pid not in self.processes():
            return False
        with suppress(ProcessLookupError):
            os.kill(pid, signal.SIGKILL)
        self.wait(lambda: pid not in self.processes(), f"process {pid} to end")
        return True

    def installer(self):
        found = [pid for pid, command in self.processes().items() if command.split()[0].endswith("/Autoupdate")]
        require(len(found) == 1, f"Expected one installer, found {len(found)}")
        return found[0]

    def settle(self):
        """Wait until neither the installer nor its helper runs, so nothing can switch or start the app."""
        self.wait(lambda: not any("/Sparkle.framework/" in command for command in self.processes().values()),
                  "Sparkle's installer to end")

    def start(self, version=A):
        run("open", "-n", "-g", self.app)
        event = self.expect("ready")
        require(event["version"] == version, f"Started {event['version']}, not {version}")

    def started(self):
        """The ready event of an app that Sparkle started, or None after READY seconds."""
        end = time.monotonic() + READY
        while not (event := self.next("ready")) and time.monotonic() < end:
            time.sleep(0.05)
        return event

    def check(self):
        os.kill(self.pid, signal.SIGUSR1)

    def result(self):
        return self.expect("ready", "ended")

    def update(self):
        """Offer B and require it, exactly and running."""
        self.publish()
        self.check()
        self.updated(self.result())

    def updated(self, event):
        require(event["event"] == "ready" and event["version"] == B, f"B did not start: {event}")
        self.settle()
        require(digest(self.app) == self.new_digest, "The installed app is not exactly B")

    def unchanged(self):
        require(digest(self.app) == self.old_digest, "The installed app is no longer exactly A")

    def connect(self):
        link = os.open(self.state / "connection.lock", os.O_RDWR | os.O_CREAT | os.O_CLOEXEC, 0o600)
        fcntl.flock(link, fcntl.LOCK_EX | fcntl.LOCK_NB)
        self.link = link

    def disconnect(self):
        if self.link is not None:
            os.close(self.link)
            self.link = None

    def stage(self):
        """A runs with B staged, and waits because an app connected during the download."""
        self.start()
        self.publish()
        self.feed.before_archive = self.connect
        self.check()
        require(self.expect("waiting")["before"] == "switch", "The app waited too early")
        self.unchanged()
        return self.installer()

    def keep(self):
        shutil.copytree(self.app, self.previous, symlinks=True)

    def go_back(self):
        """Put the kept A back. Neither Sparkle nor a running app takes part."""
        self.settle()
        for pid in self.processes():
            self.end(pid)
        self.app.rename(self.root / "failed.app")
        self.previous.rename(self.app)
        self.unchanged()


def updates(case):
    case.start()
    case.update()
    require(digest(case.data) == case.data_digest, "The update changed settings or models")
    return "Sparkle installed exactly B and started it"


def keeps_no_copy(case):
    case.start()
    case.update()
    places = [case.apps, Path.home() / "Library/Caches" / case.id]
    kept = [path for place in places for path in place.rglob("Info.plist")
            if path.parent.parent.suffix == ".app" and plistlib.loads(path.read_bytes())["CFBundleVersion"] == A]
    if not kept:
        raise Finding("Sparkle keeps no copy of A. The app must keep one before it updates")
    return "Sparkle kept a copy of A"


def never_starts(case):
    case.new = case.build("1.2-broken", CFBundleVersion=B, ProofNeverStarts=True)
    case.new_digest = digest(case.new)
    case.keep()
    case.start()
    case.publish()
    case.check()
    case.expect("stopped before ready")
    require(case.started() is None, "The broken B became ready")
    require(digest(case.app) == case.new_digest, "Sparkle did not leave the broken B in place")
    case.go_back()
    case.start()
    require(digest(case.data) == case.data_digest, "Settings or models changed")
    return f"Sparkle left the broken B installed. After {READY} s without a ready signal the script put A back"


def offline(case):
    case.keep()
    case.start()
    case.update()
    case.feed.close()
    case.go_back()
    for _ in range(2):
        case.start()
        case.check()
        event = case.result()
        require(event["event"] == "ended" and DOWNLOAD in event["codes"], f"Expected no network: {event}")
        case.end(case.pid)
    case.unchanged()
    require(digest(case.data) == case.data_digest, "Settings or models changed")
    return "The script put A back. It started twice, with the same settings and model files"


def installer_ends(case):
    installer = case.stage()
    require(case.end(installer), "The installer had already ended")
    event = case.expect("ended")
    require(INSTALLATION in event["codes"], f"Unexpected error: {event}")
    case.settle()
    require(case.pid in case.processes(), "A ended with the installer")
    case.unchanged()
    case.disconnect()
    case.update()
    return "A kept running unchanged. The next try worked"


def both_end(case):
    installer = case.stage()
    # Stopped first, so it cannot switch when it sees A end.
    os.kill(installer, signal.SIGSTOP)
    for pid in case.processes():
        case.end(pid)
    case.unchanged()
    case.disconnect()
    case.start()
    case.update()
    return "A stayed whole. The script started it again, and the next try worked"


def installer_ends_late(case):
    installer = case.stage()
    case.disconnect()

    def installed():
        with suppress(FileNotFoundError):
            return plistlib.loads((case.app / "Contents/Info.plist").read_bytes())["CFBundleVersion"]

    case.wait(lambda: installed() == B, "B to be in place", pause=0.0005)
    # Without a look at the processes first: the installer asks its helper to start B right after the switch.
    with suppress(ProcessLookupError):
        os.kill(installer, signal.SIGKILL)
    case.settle()
    require(digest(case.app) == case.new_digest, "The installed app is not exactly B")
    if event := case.started():
        case.updated(event)
        return "B was whole and Sparkle started it. The installer had asked for that before it could be ended"
    require(not case.processes(), "B runs but is not ready")
    case.start(B)
    raise Finding("B was whole, but A had quit for the switch and Sparkle did not start B. "
                  "It worked once the script started it")


def not_writable(case):
    case.start()
    case.publish()
    case.apps.chmod(0o555)
    case.check()
    case.expect("not writable")
    require(not case.feed.requests, "The app asked for an update it cannot install")
    case.unchanged()
    case.apps.chmod(0o755)
    case.update()
    return ("The app itself refused before it asked Sparkle, which would ask for an administrator password "
            "(read in its source, not run). It updated once the folder was writable")


def locked_late(case):
    case.stage()
    case.apps.chmod(0o555)
    case.disconnect()
    case.expect("installing")
    case.settle()
    case.unchanged()
    running = case.pid in case.processes() or case.next("ready")
    case.apps.chmod(0o755)
    if not running:
        case.start()
        case.update()
        raise Finding("A stayed whole, but it had quit for the switch and Sparkle did not start it again. "
                      "Once the script started it, it updated")
    return "A stayed whole and running"


def waits(case):
    case.connect()
    case.start()
    case.publish()
    case.check()
    require(case.expect("waiting")["before"] == "check", "The app did not wait before it checked")
    require(not case.feed.requests, "The app asked for an update while an app was connected")
    case.feed.before_archive = case.connect
    case.disconnect()
    require(case.expect("waiting")["before"] == "switch", "The app did not wait before the switch")
    case.unchanged()
    require(case.pid in case.processes(), "A ended while an app was connected")
    case.disconnect()
    case.updated(case.result())
    return "No request while connected, and no switch while an app that connected later stayed. Then B"


def drops(case):
    drop = case.state / "drop-when-connected"
    drop.touch()
    case.start()
    case.publish()
    case.feed.before_archive = case.connect
    case.check()
    case.expect("dropped")
    require(not case.expect("ended")["codes"], "Dropping the update was an error")
    case.settle()
    case.end(case.pid)
    case.unchanged()
    case.disconnect()
    case.start()
    case.update()
    return "The app dropped the staged update when an app connected. A could end safely and updated later"


def ends_while_connected(case):
    case.stage()
    require(case.end(case.pid), "A had already ended")
    case.settle()
    if digest(case.app) == case.new_digest:
        raise Finding("A ended while an app was connected, and Sparkle still switched to B")
    case.unchanged()
    return "Sparkle left A in place"


def bad_feed(code, older_app=False, **bad):
    def check(case):
        case.start()
        case.publish(case.build(OLDER) if older_app else None, **bad)
        case.check()
        event = case.result()
        if event["event"] == "ready":
            case.settle()
            raise Finding(f"Sparkle accepted it and installed {event['version']}")
        require(code in event["codes"], f"Expected Sparkle error {code}: {event}")
        case.settle()
        require(case.pid in case.processes(), "A ended")
        case.unchanged()
        case.update()
        return f"Sparkle refused it with error {code}. The same app then took the good feed"
    return check


def after_20_days(case):
    # Sparkle's own record of the first bad signature.
    first = {"SUInitialFailedFeedSigningValidationDate": datetime(2001, 1, 1)}
    run("defaults", "import", case.id, "-", input=plistlib.dumps(first).decode())
    return bad_feed(VALIDATION, channel=CHANNEL, alter_feed=True)(case)


# Name, check, whether a finding is known, and changes to the apps' Info.plist.
CASES = [
    ("A updates to B", updates, False, {}),
    ("Copy of A after an update", keeps_no_copy, True, {}),
    ("B never starts", never_starts, False, {}),
    ("Back to A without a network", offline, False, {}),
    ("Installer ends before the switch", installer_ends, False, {}),
    ("App and installer end before the switch", both_end, False, {}),
    ("Installer ends right after the switch", installer_ends_late, True, {}),
    ("Folder not writable", not_writable, False, {}),
    ("Folder not writable once staged", locked_late, True, {}),
    ("Update waits for a connected app", waits, False, {}),
    ("Staged update dropped for a connected app", drops, False, {}),
    ("A ends with a staged update", ends_while_connected, True, {}),
    ("Feed: wrong channel", bad_feed(NO_UPDATE, channel=CHANNEL), False, {}),
    ("Feed: older version", bad_feed(NO_UPDATE, older_app=True, version=OLDER), False, {}),
    ("Feed: older app with a newer number", bad_feed(DOWNGRADE, older_app=True), False, {}),
    ("Feed: expired, dated 2001", bad_feed(NO_UPDATE, date="Mon, 01 Jan 2001 00:00:00 +0000"), True, {}),
    ("Feed: altered archive", bad_feed(VALIDATION, alter_archive=True), False, {}),
    ("Feed: altered", bad_feed(VALIDATION, channel=CHANNEL, alter_feed=True), False, {}),
    ("Feed: altered, with Sparkle's default of unsigned feeds",
     bad_feed(VALIDATION, channel=CHANNEL, alter_feed=True), True,
     {"SURequireSignedFeed": None, "SUSignedFeedFailureExpirationInterval": None}),
    ("Feed: altered, after Sparkle's default of 20 days", after_20_days, True,
     {"SUSignedFeedFailureExpirationInterval": None}),
]


class Lab:
    def __init__(self, root, sparkle):
        self.root, self.sparkle = root, sparkle
        self.end = time.monotonic() + WHOLE_RUN
        self.key, self.public = run("xcrun", "swift", "-", input=KEYS).split()[-2:]
        self.program = root / "Proof"
        run("xcrun", "clang", "-fobjc-arc", "-Wall", "-Wextra", "-Werror", "-Wno-unused-parameter",
            "-mmacosx-version-min=15.0", "-F", sparkle, "-framework", "AppKit", "-framework", "Sparkle",
            "-Wl,-rpath,@executable_path/../Frameworks", APP, "-o", self.program)

    def sign(self, path):
        """The signature of an archive. A feed is signed in place."""
        done = subprocess.run([self.sparkle / "bin/sign_update", "--ed-key-file", "-", "-p", path],
                              input=self.key + "\n", capture_output=True, text=True, timeout=60)
        # Its error message can contain the key.
        require(done.returncode == 0, f"sign_update failed with {done.returncode}")
        return done.stdout.strip()

    def prove(self, name, check, info):
        with Case(self, name, info) as case:
            try:
                case.install()
                return check(case)
            except Finding:
                raise
            except Exception:
                print(f"--- {name}: events, requests, processes")
                print(*case.events(), case.feed.requests, case.processes(), sep="\n")
                with suppress(Exception):
                    print(run("log", "show", "--last", "3m", "--style", "compact", "--predicate",
                              'subsystem == "org.sparkle-project.Sparkle"'), flush=True)
                raise


def prove_all(cases, prove):
    """[(name, result, detail)]. Without a first update that works, the other cases say nothing."""
    results = []
    for name, check, known, info in cases:
        try:
            result, detail = "pass", prove(name, check, info)
        except Finding as finding:
            result, detail = "finding" if known else "NEW FINDING", str(finding)
        except Exception as error:
            traceback.print_exc()
            result, detail = "FAILED", str(error) or type(error).__name__
        results.append((name, result, detail))
        print(f"{result}: {name}: {detail}", flush=True)
        if len(results) == 1 and result != "pass":
            break
    return results


def table(results):
    def cell(text):
        return " ".join(text.replace("|", "\\|").split())[:400]
    return "\n".join(["| Case | Result | What happened |", "| --- | --- | --- |",
                      *(f"| {cell(name)} | {result} | {cell(detail)} |" for name, result, detail in results)])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("sparkle", type=Path, help="the folder of the unpacked Sparkle release")
    sparkle = parser.parse_args().sparkle.resolve(strict=True)
    info = plistlib.loads((sparkle / "Sparkle.framework/Resources/Info.plist").read_bytes())
    with TemporaryDirectory(prefix="boubou-updates-", dir=os.environ["RUNNER_TEMP"],
                          ignore_cleanup_errors=True) as folder:
        results = prove_all(CASES, Lab(Path(folder).resolve(), sparkle).prove)
    summary = (f"### Sparkle {info['CFBundleShortVersionString']} on macOS {platform.mac_ver()[0]}, ad hoc signed\n\n{table(results)}\n\n"
               "A finding is something Sparkle does not cover. Signed and notarized builds are not tested here.\n\n"
               "These builds have no team ID, so Sparkle swaps A and B in one step. If an update has a team ID and "
               "Sparkle's Autoupdate is not signed by the same team, it moves A out and then B in. An interruption "
               "between the two would leave no app in place (read in its source, not run).\n")
    print(summary)
    if path := os.environ.get("GITHUB_STEP_SUMMARY"):
        with open(path, "a", encoding="utf-8") as file:
            file.write(summary)
    good = len(results) == len(CASES) and all(result in ("pass", "finding") for _, result, _ in results)
    return 0 if good else 1


if __name__ == "__main__":
    sys.exit(main())
