"""Paste the generated install commands into real shells, with synthetic downloads and a temporary home."""

import hashlib
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tarfile
from tempfile import TemporaryDirectory
import time
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "desktop/packaging"))
import commands

VERSION = "1.2.3"
CHANNEL = "current"
STALE = "Run the command again or check runboubou.com/download."
# Plays both the download and the service probe.
CURL = """#!/bin/sh
case "$*" in *https://127.0.0.1:2682/) exit "${SERVICE:-7}";; esac
[ -z "$SLOW" ] || { touch "$HOME/started"; sleep 10; }
case " $* " in *" -C - "*) resume=yes;; esac
while [ "$1" != -o ]; do shift; done
case "$3" in
*/stable.json)
    [ -z "$resume" ] || exit 33
    [ ! -f "$2" ] || CHANNEL="${AFTER_DOWNLOAD:-$CHANNEL}"
    printf "%s" "$CHANNEL" > "$2";;
*) if [ "$INTERRUPT" ]; then
       [ "$resume" ] || exit 1
       if [ ! -f "$2" ]; then head -c 12 "$DOWNLOAD" > "$2"; exit 18; fi
       if [ "$(wc -c < "$2")" -eq 12 ]; then
           head -c 24 "$DOWNLOAD" > "$2"
           exit 28
       fi
       tail -c +25 "$DOWNLOAD" >> "$2"
   else
       cp "$DOWNLOAD" "$2"
   fi;;
esac
"""
# Links the command as the real installer does, unless something else already has the name.
INSTALLER = """#!/bin/sh
echo "$@" > "$HOME/installer-ran"
[ -z "$INSTALL_EXIT" ] || exit "$INSTALL_EXIT"
mkdir -p "$HOME/.local/bin" "$(dirname "$HOME/{program}")"
cat > "$HOME/{program}" <<"END"
#!/bin/sh
case ${{0##*/}} in boubou*) echo boubou {version};; *) echo "Opened the panel";; esac
END
chmod +x "$HOME/{program}"
[ "{program}" = "{command}" ] || ln -sfn current/BouBou "$HOME/{command}"
[ -e "$HOME/.local/bin/boubou" ] || ln -s "$HOME/{command}" "$HOME/.local/bin/boubou"
"""


def command(target, path=None):
    data = path.read_bytes() if path else b"x"
    name = path.name if path else "BouBou-Setup.exe"
    url = f"https://dl.runboubou.com/{target.split('-')[0]}/{VERSION}/{name}"
    artifact = dict(url=url, size=len(data), sha256=hashlib.sha256(data).hexdigest())
    return commands.command(target, VERSION, artifact, hashlib.sha256(CHANNEL.encode()).hexdigest())


def program(path, text):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text)
    path.chmod(0o755)


# An isolated PowerShell process with a local transport and publisher fixture, no registry or network.
def paste_powershell():
    item = dict(url="https://dl.runboubou.com/windows/1.2.3/BouBou-Setup.exe", size=1, sha256=hashlib.sha256(b"x").hexdigest())
    offer = dict(version=VERSION, artifacts={key: item for key in ("linux-x64", "macos-arm64", "windows-x64")})
    hosted = commands.downloads(offer, hashlib.sha256(CHANNEL.encode()).hexdigest())
    fetch = hosted["commands"]["windows-x64"].replace("irm ", "Get-Fixture ", 1)
    line = hosted["scripts"]["install.ps1"].rstrip()
    line = line.replace(r'& "$env:SystemRoot\System32\curl.exe"', "& $download")
    return r"""
$ErrorActionPreference = 'Stop'
$env:LOCALAPPDATA = (New-Item -ItemType Directory ('Test Home ' + [char]0x5BB6)).FullName
$serviceFolder = Join-Path $env:LOCALAPPDATA 'BouBou\serve\127.0.0.1'
$null = New-Item -ItemType Directory $serviceFolder
Set-Content -LiteralPath (Join-Path $serviceFolder 'certificate.pem') -Value 'fixture'
$folder = Join-Path $env:LOCALAPPDATA BouBouApp\current
$binFolder = Join-Path $env:LOCALAPPDATA BouBou\bin
$null = New-Item -ItemType Directory $folder,$binFolder
$program = Join-Path $folder boubou-cli.exe
$launcher = Join-Path $folder boubou-launcher.exe
$conflict = Join-Path $binFolder boubou.exe
Add-Type -OutputType ConsoleApplication -OutputAssembly $program -TypeDefinition '
public class Probe {
    public static void Main(string[] args) {
        if (args.Length != 1 || args[0] != "--version") System.Environment.Exit(2);
        System.Console.WriteLine("boubou @VERSION@");
    }
}'
Copy-Item -LiteralPath $program -Destination $launcher
Set-Content -LiteralPath $conflict -Value 'foreign'
$download = {
    $name = $args[$args.Length-2]
    if ($args -contains '--cacert') {
        if ($PWD.Path -ne $serviceFolder -or $name -cne 'certificate.pem') { throw 'Unexpected certificate path' }
        $global:LASTEXITCODE = 0
        return
    }
    $body = if ($name -eq "stable.json") {
        if ($args -contains '-C') { throw 'Resumed the offer' }
        $offer
    } else {
        $global:downloads++
        if ($interrupt -and $args -contains '-C') {
            $global:LASTEXITCODE = if ($interrupt -eq 2) { 18 } else { 33 }
            $global:interrupt--
            return
        }
        if ($withdrawDuringDownload) { $global:offer = 'withdrawn' }
        "x"
    }
    [IO.File]::WriteAllBytes((Join-Path $PWD $name), [Text.Encoding]::ASCII.GetBytes($body))
    $global:LASTEXITCODE = 0
}
function Get-AuthenticodeSignature($LiteralPath) {
    $state = if ($LiteralPath -eq $conflict -and (Get-Item $LiteralPath).Length -lt 100) { "NotSigned" } else { "Valid" }
    @{ Status = $state; SignerCertificate = @{ Subject = '@PUBLISHER@' } }
}
function Start-Process($FilePath, $ArgumentList, [switch]$PassThru) {
    if ($ArgumentList -ne '--silent' -or !$PassThru) { throw 'Unexpected Setup arguments' }
    $global:started++
    $probe = [pscustomobject]@{ ExitCode = $setupExit }
    Add-Member -InputObject $probe -MemberType ScriptMethod -Name WaitForExit -Value { $global:waited++ }
    $probe
}
function Get-Fixture($url) {
    if ($url -ne 'https://runboubou.com/install.ps1') { throw 'Unexpected script URL' }
    @'
@SCRIPT@
'@
}
$global:downloads = $global:started = $global:waited = 0
$setupExit = 0
$offer = '@CHANNEL@'
@LINE@
if ($LASTEXITCODE -ne 0 -or $started -ne 1 -or $waited -ne 1 -or ($env:Path -split ';') -contains $binFolder -or
    (Get-Content -LiteralPath $conflict) -ne 'foreign') { throw 'Failed to preserve the foreign command' }
Copy-Item -LiteralPath $launcher -Destination $conflict -Force
$global:interrupt = 2
@LINE@
if ($LASTEXITCODE -ne 0 -or $started -ne 2 -or $waited -ne 2 -or ($env:Path -split ';') -notcontains $binFolder) {
    throw 'The invoking shell cannot find the installed command'
}
if ((boubou --version) -cne 'boubou @VERSION@' -or $LASTEXITCODE) { throw 'Wrong command in this window' }
foreach ($setupExit in 7,9,10) {
    @LINE@
    if ($LASTEXITCODE -eq 0) { throw "Ignored Setup failure $setupExit" }
}
$withdrawDuringDownload = $true
@LINE@
if ($LASTEXITCODE -eq 0) { throw 'Ignored withdrawal during download' }
@LINE@
if ($LASTEXITCODE -eq 0 -or $downloads -ne 8 -or $started -ne 5 -or (Get-ChildItem $env:LOCALAPPDATA -Filter BouBou-Setup-* )) {
    throw 'Ran a withdrawn installer or left staging'
}
exit 0
""".replace("@PUBLISHER@", commands.SIGNER["publisher"]).replace("@VERSION@", VERSION).replace(
        "@CHANNEL@", CHANNEL).replace("@SCRIPT@", line).replace("@LINE@", fetch)


class InstallCommands(unittest.TestCase):
    def setUp(self):
        folder = TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name).resolve()
        self.home, self.tools = self.root / "hömé dir", self.root / "tools"
        self.home.mkdir()
        program(self.tools / "curl", CURL)
        self.shared = self.root / "local/bin/boubou"
        self.shared.parent.mkdir(parents=True)
        program(self.tools / "sudo", '#!/bin/sh\ntouch "$HOME/prompted"\n[ -z "$DECLINE" ] || exit 1\nexec "$@"\n')
        self.env = {"CHANNEL": CHANNEL, "HOME": str(self.home), "TERM": "dumb",
                    "PATH": f"{self.tools}:{self.shared.parent}:/usr/bin:/bin:/usr/sbin:/sbin"}

    def isolate(self, script):
        return script.replace("/usr/local", str(self.root / "local")).replace("/usr/bin/sudo", str(self.tools / "sudo"))

    def linux(self):
        program(self.tools / "uname", '#!/bin/sh\ncase "$1" in -s) echo Linux;; *) echo Linux x86_64;; esac\n')
        program(self.tools / "getconf", "#!/bin/sh\necho glibc 2.39\n")
        program(self.root / "BouBou",
                INSTALLER.format(program=".local/opt/boubou/current/BouBou", command=".local/opt/boubou/boubou",
                                 version=VERSION))
        archive = self.root / "BouBou-linux-x64.tar.gz"
        with tarfile.open(archive, "w:gz") as tar:
            tar.add(self.root / "BouBou", "BouBou/BouBou")
        self.env["DOWNLOAD"] = str(archive)
        return self.isolate(command("linux-x64", archive))

    def paste(self, line, before="", after="", shell=("/bin/bash", "--norc", "--noediting", "-i"), **env):
        """Type the line into an interactive shell, as a paste without bracketing does."""
        text = f"{before}\n{line}\necho status=$?\n{after}\nexit 0\n"
        return subprocess.run(shell, input=text, env=self.env | env, cwd=self.root, encoding="utf-8",
                              stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=60).stdout

    def assert_clean(self):
        self.assertEqual(list(self.home.glob(".boubou-install.*")), [])

    def test_the_pasting_shell_can_run_the_installed_command(self):
        line = self.linux()
        certificate = self.home / ".boubou/serve/127.0.0.1/certificate.pem"
        certificate.parent.mkdir(parents=True)
        certificate.touch()
        output = self.paste(line, before="set -u; alias curl=false tar=false rm=false",
                            after="boubou --version; echo left=${dir-}${file-}${status-}${cli-}${found-}", SERVICE="0")
        self.assertEqual((self.home / "installer-ran").read_text(), "--install --silent\n")
        for text in (f"BouBou {VERSION} is installed.", "Local service: running.",
                     'Try it: boubou run pocket-tts:english_2026-10 "The first boat leaves at sunrise."',
                     "status=0", f"boubou {VERSION}\n", "left=\n"):
            self.assertIn(text, output)
        self.assertNotIn("Another boubou", output)
        self.assert_clean()

        output = self.paste(line, after="echo path=$PATH", PATH=f"{self.env['PATH']}:{self.home}/.local/bin")
        self.assertIn("Local service: not running.", output)
        self.assertEqual(output.rpartition("path=")[2].count(".local/bin"), 1)

    def hosted(self, platform):
        file = Path(self.env["DOWNLOAD"])
        item = dict(url=f"https://dl.runboubou.com/{platform}/{VERSION}/" + file.name,
                    size=file.stat().st_size, sha256=hashlib.sha256(file.read_bytes()).hexdigest())
        offer = dict(version=VERSION, artifacts={key: item for key in ("linux-x64", "macos-arm64", "windows-x64")})
        release = commands.downloads(offer, hashlib.sha256(CHANNEL.encode()).hexdigest())
        line = release["commands"]["linux-x64"]
        self.assertEqual(line, "curl -fsSL https://runboubou.com/install.sh | sh")
        self.assertEqual(line, release["commands"]["macos-arm64"])
        readme = (Path(__file__).resolve().parents[2] / "README.md").read_text()
        self.assertEqual(readme.splitlines().count(line), 2)
        shell = self.isolate(release["scripts"]["install.sh"])
        program(self.tools / "curl", '#!/bin/sh\ncase "$*" in *https://runboubou.com/install.sh) '
                'cat "$HOME/install.sh"; exit "${FETCH_STATUS:-0}";; esac\n' + CURL)
        return line, shell

    def test_hosted_script_selects_the_package_and_rechecks_after_download(self):
        self.linux()
        line, shell = self.hosted("linux")
        script = self.home / "install.sh"
        ran = self.home / "installer-ran"
        shells = [("/bin/bash", "--norc", "--noediting", "-i")]
        if shutil.which("zsh"):
            shells.append(("zsh", "-fi"))
        # A bare pipe returns sh's status, even on an empty response.
        # Neither empty input nor an incomplete case may start the installer.
        for body in ("", shell.rsplit("esac", 1)[0]):
            script.write_text(body)
            for caller in shells:
                output = self.paste(line, shell=caller, FETCH_STATUS="18")
                self.assertNotIn("is installed.", output)
                self.assertFalse(ran.exists())
                self.assertFalse(self.shared.exists())
        script.write_text(shell)
        self.assertIn(STALE, self.paste(line, AFTER_DOWNLOAD="withdrawn"))
        self.assertFalse(ran.exists())
        result = self.paste(line, after="echo path=$PATH; boubou --version")
        self.assertIn(f"path={self.env['PATH']}\n", result)
        self.assertEqual(self.shared.read_text(), commands.launcher(False))
        self.assertFalse((self.home / "prompted").exists())
        first = self.shared.stat().st_ino
        self.assertIn("status=0", result)
        self.assertIn("Try it: boubou run", result)
        self.assertIn(f"boubou {VERSION}\n", result.rpartition("status=0")[2])
        self.assertEqual(ran.read_text(), "--install --silent\n")
        result = self.paste(line, PATH=f"{self.env['PATH']}:{self.home}/.local/bin", after="boubou --version")
        self.assertIn(f"boubou {VERSION}\n", result.rpartition("status=0")[2])
        if shutil.which("zsh"):
            result = self.paste(line, shell=("zsh", "-fi"), after="boubou --version")
            self.assertIn(f"boubou {VERSION}\n", result.rpartition("status=0")[2])
        self.assertEqual(self.shared.stat().st_ino, first)
        program(self.tools / "uname", "#!/bin/sh\necho Other\n")
        self.assertIn("status=1", self.paste(line))
        self.assert_clean()

    def test_only_registers_a_shared_command_if_needed_and_authorized(self):
        line = self.linux()
        self.shared.parent.rmdir()
        self.shared.parent.parent.rmdir()
        prompted = self.home / "prompted"
        personal = self.home / ".local/bin"
        output = self.paste(line, PATH=f"{self.env['PATH']}:{personal}", after="boubou --version")
        self.assertIn(f"boubou {VERSION}\n", output.rpartition("status=0")[2])
        self.assertFalse(prompted.exists())
        self.assertFalse(self.shared.exists())

        output = self.paste(line, DECLINE="1", after='echo "$PATH"')
        self.assertTrue(prompted.exists())
        self.assertFalse(self.shared.exists())
        self.assertIn("status=1", output)
        self.assertIn("export PATH=", output)
        self.assertIn("Use the full path", output)
        self.assertIn(self.env["PATH"], output)

        output = self.paste(line, after="boubou --version")
        self.assertIn(f"boubou {VERSION}\n", output.rpartition("status=0")[2])
        self.assertNotIn(str(self.home), self.shared.read_text())
        other = self.root / "second home"
        program(other / ".local/opt/boubou/boubou", '#!/bin/sh\nprintf "%s\\n" "$@"\nexit 42\n')
        result = subprocess.run([self.shared, "run", "two words"], env=self.env | {"HOME": str(other)},
                                capture_output=True, text=True)
        self.assertEqual((result.returncode, result.stdout), (42, "run\ntwo words\n"))

    def test_another_boubou_is_reported_and_never_run(self):
        line = self.linux()
        program(self.shared, "#!/bin/sh\ntouch ran\n")
        output = self.paste(line, before="alias boubou='touch ran'", after="alias boubou")
        self.assertIn(f"left unchanged: {self.shared}\n", output)
        self.assertIn("export PATH=", output)
        self.assertIn("touch ran", output.rpartition("status=1")[2])
        self.assertEqual(self.shared.read_text(), "#!/bin/sh\ntouch ran\n")
        self.assertFalse((self.root / "ran").exists())
        self.shared.unlink()
        self.shared.symlink_to("missing")
        output = self.paste(line)
        self.assertIn("status=1", output)
        self.assertEqual(os.readlink(self.shared), "missing")
        self.assertFalse((self.home / "prompted").exists())
        self.shared.unlink()

        # Something else already has our name in a folder that is not on the PATH. It must not get there.
        link = self.home / ".local/bin/boubou"
        link.unlink()
        program(link, "#!/bin/sh\ntouch ran\n")
        output = self.paste(line, after="echo path=$PATH")
        self.assertIn("boubou is not on your PATH.", output)
        self.assertNotIn(".local/bin", output.rpartition("path=")[2])
        self.assertFalse((self.root / "ran").exists())

    def test_a_failure_says_what_happened_and_leaves_nothing(self):
        line = self.linux()
        short, changed = self.root / "short", self.root / "changed"
        data = Path(self.env["DOWNLOAD"]).read_bytes()
        short.write_bytes(data[:-1])
        changed.write_bytes(data[:-1] + bytes([data[-1] ^ 1]))
        for env, status, message, ran in (({"DOWNLOAD": "/nonexistent"}, 1, "The download failed.", False),
                                          ({"DOWNLOAD": str(short)}, 1, "The download is incomplete.", False),
                                          ({"DOWNLOAD": str(changed)}, 1, "does not match this release.", False),
                                          ({"INSTALL_EXIT": "9"}, 9, "did not finish (code 9).", True),
                                          ({"INSTALL_EXIT": "130"}, 130, "Installation was cancelled.", True)):
            with self.subTest(message=message):
                output = self.paste(line, after="echo path=$PATH", **env)
                self.assertIn(message, output)
                self.assertIn(f"status={status}\n", output)
                self.assertNotIn(".local/bin", output.rpartition("path=")[2])
                self.assertEqual((self.home / "installer-ran").exists(), ran)
                self.assert_clean()
        program(self.tools / "uname", "#!/bin/sh\necho Linux aarch64\n")
        self.assertIn("needs Linux on x86-64 with glibc", self.paste(line))

    def test_resume_reuses_only_package_bytes_and_rechecks_the_offer(self):
        line = self.linux()
        self.assertIn(STALE, self.paste(line, INTERRUPT="1", AFTER_DOWNLOAD="withdrawn"))
        self.assertFalse((self.home / "installer-ran").exists())
        self.assertIn("status=0", self.paste(line, INTERRUPT="1"))
        self.assertTrue((self.home / "installer-ran").exists())
        self.assert_clean()

    def test_stale_commands_stop_before_download_or_if_replaced_during_download(self):
        line = self.linux()
        self.assertIn(STALE, self.paste(line, CHANNEL="newer", DOWNLOAD="missing"))
        self.assertIn(STALE, self.paste(line, AFTER_DOWNLOAD="withdrawn"))
        self.assertFalse((self.home / "installer-ran").exists())
        self.assert_clean()

    def test_cancelling_the_download_cleans_up(self):
        self.linux()
        _, script = self.hosted("linux")
        # Test the shell that reads the pipe. Ubuntu's dash can exit before its child finishes.
        started = self.home / "started"
        with subprocess.Popen([shutil.which("dash") or "sh", "-c", script], env=self.env | {"SLOW": "1"},
                              stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, start_new_session=True) as shell:
            deadline = time.monotonic() + 10
            while not started.exists() and time.monotonic() < deadline:
                time.sleep(0.05)
            os.killpg(shell.pid, signal.SIGINT)
            # Reading to EOF first would also wait for an orphaned child.
            self.assertEqual(shell.wait(timeout=10), 130)
            self.assert_clean()
            self.assertIn("Cancelled. Nothing was changed.", shell.stdout.read())
        self.assertFalse((self.home / "installer-ran").exists())

    @unittest.skipUnless(sys.platform == "darwin", "Needs hdiutil")
    def test_mac_checks_mounts_and_detaches_the_image(self):
        source = self.root / "image"
        program(source / "BouBou.app/Contents/MacOS/BouBou",
                INSTALLER.format(program=commands.MAC_CLI, command=commands.MAC_CLI, version=VERSION))
        image = self.root / "BouBou.dmg"
        subprocess.run(["hdiutil", "create", "-quiet", "-fs", "HFS+", "-srcfolder", source, image], check=True)
        self.env["DOWNLOAD"] = str(image)

        def personal_app(script):
            return script.replace('"/Applications/BouBou.app', f'"{self.root}/Applications/BouBou.app').replace(
                'bundle=/Applications/BouBou.app', f'bundle={self.root}/Applications/BouBou.app')

        line, shell = self.hosted("macos")
        script = self.home / "install.sh"
        shell = personal_app(shell).replace("/usr/bin/curl", str(self.tools / "curl"))
        script.write_text(shell)
        zsh = ("/bin/zsh", "-fi")
        output = self.paste(line, shell=zsh)
        self.assertIn("Apple could not verify the disk image.", output)
        self.assertFalse((self.home / "installer-ran").exists())
        self.assert_clean()

        # Accepts everything except a real /Applications/BouBou.app, which this test must not touch.
        program(self.tools / "codesign", '#!/bin/sh\ncase "$*" in *" /Applications/"*) exit 1;; esac\n'
                                         "echo TeamIdentifier=TEST >&2\n")
        program(self.tools / "spctl", "#!/bin/sh\n")
        shell = shell.replace("/usr/bin/codesign", str(self.tools / "codesign"))
        script.write_text(shell.replace("/usr/sbin/spctl", str(self.tools / "spctl")))
        output = self.paste(line, shell=zsh, before="alias boubou='touch ran'", after="unalias boubou\nboubou --version")
        self.assertIn(f"BouBou {VERSION} is installed.", output)
        self.assertEqual(self.shared.read_text(), personal_app(commands.launcher(True)))
        self.assertIn(f"boubou {VERSION}\n", output.rpartition("status=0")[2])
        self.assertNotIn(str(self.home), subprocess.check_output(["/sbin/mount"], text=True))
        self.assert_clean()

        # An earlier relative link in ~/bin counts. An older command in ~/.local/bin is neither used nor put on the PATH.
        older = self.home / ".local/bin/boubou"
        older.unlink()
        # Two signed copies, but Desktop selects the per-user one. Point the
        # shared location at a second fixture, never the machine's actual app.
        shared = self.root / commands.MAC_CLI
        program(shared, "#!/bin/sh\necho boubou 0.1.0\n")
        older.symlink_to(shared)
        (self.home / "bin").mkdir()
        (self.home / "bin/boubou").symlink_to(f"../{commands.MAC_CLI}")
        output = self.paste(line, shell=zsh, after="echo path=$PATH; boubou --version")
        self.assertIn(f"BouBou {VERSION} is installed.", output)
        self.assertIn("Try it: boubou run", output)
        self.assertIn(f"path={self.env['PATH']}\nboubou {VERSION}\n", output)
        foreign = self.tools / "boubou"
        program(foreign, "#!/bin/sh\ntouch ran\n")
        fix = 'export PATH="$HOME/bin:$PATH"'
        output = self.paste(line, shell=zsh, after=f"{fix}\nboubou --version")
        self.assertIn(f"left unchanged: {foreign}\n", output)
        self.assertIn("export PATH=", output)
        self.assertIn(f"boubou {VERSION}\n", output.rpartition("status=0")[2])
        self.assertFalse((self.root / "ran").exists())

    def test_powershell_command(self):
        line = command("windows-x64")
        self.assertIn(f"-ceq '{commands.SIGNER['publisher']}'", line)
        self.assertNotIn("\n", line)
        shell = shutil.which("powershell") or shutil.which("pwsh")
        if not shell:
            self.skipTest("Needs PowerShell")
        check = ("$errors = $null; $null = [Management.Automation.Language.Parser]::ParseInput($env:LINE, [ref]$null, "
                 "[ref]$errors); $errors | Out-String; exit $errors.Count")
        result = subprocess.run([shell, "-NoProfile", "-NonInteractive", "-Command", check],
                                env=os.environ | {"LINE": line}, capture_output=True, text=True, timeout=60)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    @unittest.skipUnless(sys.platform == "win32", "Needs Windows PowerShell")
    def test_powershell_preserves_a_foreign_command_and_stops_at_withdrawal(self):
        script = self.root / "paste.ps1"
        script.write_text(paste_powershell(), encoding="utf-8-sig")
        run = subprocess.run(["powershell", "-NoProfile", "-NonInteractive", "-File", script],
                             cwd=self.root, capture_output=True, text=True, timeout=60)
        self.assertEqual(run.returncode, 0, run.stdout + run.stderr)
        self.assertIn("current\\boubou-cli.exe", run.stdout)
        self.assertIn("Local service: running.", run.stdout)
        self.assertIn("Check your connection or get a new installer", run.stdout + run.stderr)
        self.assertIn("rename that folder", run.stdout + run.stderr)
        self.assertEqual((run.stdout + run.stderr).count(STALE), 3)


if __name__ == "__main__":
    unittest.main()
