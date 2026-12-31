"""Paste the generated install commands into real shells, with synthetic downloads and a temporary home."""

import base64
import hashlib
import json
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

VERSION = "1.2.3-beta.4"
# Plays both the download and the service probe.
CURL = """#!/bin/sh
case "$*" in *https://127.0.0.1:2682/) exit "${SERVICE:-7}";; esac
[ -z "$SLOW" ] || { touch "$HOME/started"; sleep 10; }
while [ "$1" != -o ]; do shift; done
case "$3" in */stable.json) printf "%s" "$CHANNEL" > "$2";; *) cp "$DOWNLOAD" "$2";; esac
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


def offer(target, path=None):
    data = path.read_bytes() if path else b"x"
    digest = hashlib.sha256(data).hexdigest()
    return {"url": f"https://dl.runboubou.com/{VERSION}/BouBou{commands.SUFFIXES[target]}", "size": len(data),
            "sha256": digest, "payload_sha256": digest if target == "windows-x64" else "1" * 64}


def envelope(target, artifact, version=VERSION, expires=4_000_000_000, withdrawn=(), sequence=1):
    signed = json.dumps(dict(sequence=sequence, expires=expires, version=version,
                             artifacts={target: artifact}, withdrawn=withdrawn))
    # The release authority validates the signature before command generation.
    return json.dumps({"signed": base64.urlsafe_b64encode(signed.encode()).decode().rstrip("="),
                       "signature": "fixture"}).encode()


def program(path, text):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text)
    path.chmod(0o755)


# An isolated PowerShell process with a local transport and publisher fixture, no registry or network.
def paste_powershell():
    line = commands.command("windows-x64", envelope("windows-x64", offer("windows-x64")))
    line = line.replace(r'& "$env:SystemRoot\System32\curl.exe"', "& $download")
    channel = envelope("windows-x64", offer("windows-x64")).decode()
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
    $body = if ($name -eq "stable.json") { $offer } else { "x" }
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
$global:started = $global:waited = 0
$setupExit = 0
$offer = '@CHANNEL@'
@LINE@
if ($LASTEXITCODE -ne 0 -or $started -ne 1 -or $waited -ne 1 -or ($env:Path -split ';') -contains $binFolder -or
    (Get-Content -LiteralPath $conflict) -ne 'foreign') { throw 'Failed to preserve the foreign command' }
Copy-Item -LiteralPath $launcher -Destination $conflict -Force
@LINE@
if ($LASTEXITCODE -ne 0 -or $started -ne 2 -or $waited -ne 2 -or ($env:Path -split ';') -notcontains $binFolder) {
    throw 'The invoking shell cannot find the installed command'
}
foreach ($setupExit in 9,10) {
    @LINE@
    if ($LASTEXITCODE -eq 0) { throw "Ignored Setup failure $setupExit" }
}
$offer = 'withdrawn'
@LINE@
if ($LASTEXITCODE -eq 0 -or $started -ne 4 -or (Get-ChildItem $env:LOCALAPPDATA -Filter BouBou-Setup-* )) {
    throw 'Ran a withdrawn installer or left staging'
}
exit 0
""".replace("@PUBLISHER@", commands.SIGNER["publisher"]).replace("@VERSION@", VERSION).replace(
        "@CHANNEL@", channel).replace("@LINE@", line)


class InstallCommands(unittest.TestCase):
    def setUp(self):
        folder = TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name).resolve()
        self.home, self.tools = self.root / "hömé dir", self.root / "tools"
        self.home.mkdir()
        program(self.tools / "curl", CURL)
        self.env = {"HOME": str(self.home), "PATH": f"{self.tools}:/usr/bin:/bin:/usr/sbin:/sbin", "TERM": "dumb"}

    def line(self, target, path=None, **kwargs):
        channel = envelope(target, offer(target, path), **kwargs)
        self.env["CHANNEL"] = channel.decode()
        return commands.command(target, channel)

    def linux(self):
        program(self.tools / "uname", "#!/bin/sh\necho Linux x86_64\n")
        program(self.tools / "getconf", "#!/bin/sh\necho glibc 2.39\n")
        program(self.root / "BouBou",
                INSTALLER.format(program=".local/opt/boubou/current/BouBou", command=".local/opt/boubou/boubou",
                                 version=VERSION))
        archive = self.root / "BouBou.tar.gz"
        with tarfile.open(archive, "w:gz") as tar:
            tar.add(self.root / "BouBou", "BouBou/BouBou")
        self.env["DOWNLOAD"] = str(archive)
        return self.line("linux-x64", archive)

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
        for text in (f"BouBou {VERSION} is installed.", "Local service: running.", 'Try it: boubou run qwen3.5:2b "Hello"',
                     "status=0", f"boubou {VERSION}\n", "left=\n"):
            self.assertIn(text, output)
        self.assertNotIn("Another boubou", output)
        self.assert_clean()

        output = self.paste(line, after="echo path=$PATH", PATH=f"{self.env['PATH']}:{self.home}/.local/bin")
        self.assertIn("Local service: not running.", output)
        self.assertEqual(output.rpartition("path=")[2].count(".local/bin"), 1)

    def test_another_boubou_is_reported_and_never_run(self):
        line = self.linux()
        foreign = self.tools / "boubou"
        cli = self.home / ".local/opt/boubou/boubou"
        for before, found, fix in (("alias boubou='touch ran'", "a shell alias", "unalias boubou"),
                                   ("boubou() { touch ran; }", "a shell function", "unset -f boubou"),
                                   ("", str(foreign), f'export PATH="{self.home}/.local/bin:$PATH"')):
            with self.subTest(found=found):
                if not before:
                    program(foreign, "#!/bin/sh\ntouch ran\n")
                output = self.paste(line, before=before, after=f"{fix}\nboubou --version")
                self.assertIn(f"left unchanged: {found}\n", output)
                self.assertIn(f"instead: {fix}\n", output)
                self.assertIn(f'Try it: "{cli}" run', output)
                self.assertIn(f"boubou {VERSION}\n", output.rpartition("status=0")[2])
                self.assertFalse((self.root / "ran").exists())

        # Removing an alias must not select an unrelated shim that comes next.
        fix = f'unalias boubou; export PATH="{self.home}/.local/bin:$PATH"'
        output = self.paste(line, before="alias boubou='touch ran'", after=f"{fix}\nboubou --version")
        self.assertIn(f"instead: {fix}\n", output)
        self.assertIn(f"boubou {VERSION}\n", output.rpartition("status=0")[2])
        self.assertFalse((self.root / "ran").exists())

        # Something else already has our name in a folder that is not on the PATH. It must not get there.
        link = self.home / ".local/bin/boubou"
        link.unlink()
        program(link, "#!/bin/sh\ntouch ran\n")
        foreign.unlink()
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

    def test_offer_must_still_be_current_before_running_the_installer(self):
        self.assertIn("Copy a fresh command", self.paste(self.linux(), CHANNEL="newer"))
        expired = self.line("linux-x64", Path(self.env["DOWNLOAD"]), expires=1)
        self.assertIn("Copy a fresh command", self.paste(expired))
        with self.assertRaises(ValueError):
            self.line("linux-x64", withdrawn=["1" * 64])
        self.assertFalse((self.home / "installer-ran").exists())
        self.assert_clean()

    def test_cancelling_the_download_cleans_up(self):
        shell = subprocess.Popen(["/bin/bash", "--norc", "-c", self.linux()], env=self.env | {"SLOW": "1"},
                                 stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, start_new_session=True)
        deadline = time.monotonic() + 10
        while not (self.home / "started").exists() and time.monotonic() < deadline:
            time.sleep(0.05)
        os.killpg(shell.pid, signal.SIGINT)
        self.assertIn("Cancelled. Nothing was changed.", shell.communicate(timeout=10)[0])
        self.assertNotEqual(shell.returncode, 0)
        self.assertFalse((self.home / "installer-ran").exists())
        self.assert_clean()

    @unittest.skipUnless(sys.platform == "darwin", "Needs hdiutil")
    def test_mac_checks_mounts_and_detaches_the_image(self):
        source = self.root / "image"
        program(source / "BouBou.app/Contents/MacOS/BouBou",
                INSTALLER.format(program=commands.MAC_CLI, command=commands.MAC_CLI, version=VERSION))
        image = self.root / "BouBou.dmg"
        subprocess.run(["hdiutil", "create", "-quiet", "-fs", "HFS+", "-srcfolder", source, image], check=True)
        self.env["DOWNLOAD"] = str(image)
        line = self.line("macos-arm64", image)
        line = line.replace("/usr/bin/curl", str(self.tools / "curl"))
        zsh = ("/bin/zsh", "-fi")
        output = self.paste(line, shell=zsh)
        self.assertIn("Apple could not verify the disk image.", output)
        self.assertFalse((self.home / "installer-ran").exists())
        self.assert_clean()

        # Accepts everything except a real /Applications/BouBou.app, which this test must not touch.
        program(self.tools / "codesign", '#!/bin/sh\ncase "$*" in *" /Applications/"*) exit 1;; esac\n'
                                         "echo TeamIdentifier=TEST >&2\n")
        program(self.tools / "spctl", "#!/bin/sh\n")
        line = line.replace("/usr/bin/codesign", str(self.tools / "codesign"))
        line = line.replace("/usr/sbin/spctl", str(self.tools / "spctl"))
        output = self.paste(line, shell=zsh, before="alias boubou='touch ran'", after="unalias boubou\nboubou --version")
        self.assertIn(f"BouBou {VERSION} is installed.", output)
        self.assertIn("left unchanged: a shell alias\n", output)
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
        line = line.replace('"/Applications/BouBou.app', f'"{self.root}/Applications/BouBou.app')
        line = line.replace("bundle=/Applications/BouBou.app", f"bundle={self.root}/Applications/BouBou.app")
        older.symlink_to(shared)
        (self.home / "bin").mkdir()
        (self.home / "bin/boubou").symlink_to(f"../{commands.MAC_CLI}")
        output = self.paste(line, shell=zsh, after="echo path=$PATH; boubou --version")
        self.assertIn(f"BouBou {VERSION} is installed.", output)
        self.assertIn("Try it: boubou run", output)
        self.assertIn(f"path={self.env['PATH']}:{self.home}/bin\nboubou {VERSION}\n", output)
        foreign = self.tools / "boubou"
        program(foreign, "#!/bin/sh\ntouch ran\n")
        fix = f'export PATH="{self.home}/bin:$PATH"'
        output = self.paste(line, shell=zsh, after=f"{fix}\nboubou --version")
        self.assertIn(f"left unchanged: {foreign}\n", output)
        self.assertIn(f"instead: {fix}\n", output)
        self.assertIn(f"boubou {VERSION}\n", output.rpartition("status=0")[2])
        self.assertFalse((self.root / "ran").exists())

    def test_powershell_command(self):
        line = self.line("windows-x64")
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
        self.assertIn("rename that folder", run.stdout + run.stderr)
        self.assertEqual((run.stdout + run.stderr).count("Copy a fresh command"), 2)

    def test_only_a_plain_immutable_offer_becomes_a_command(self):
        target = "windows-x64"
        setup = offer(target)
        signed = envelope(target, setup)
        for invalid in (envelope(target, setup, sequence=0), signed + b" " * 65536,
                        envelope(target, setup | {"payload_sha256": "0" * 64}),
                        json.dumps({"signed": json.loads(signed)["signed"]}).encode()):
            with self.assertRaises(ValueError):
                commands.command(target, invalid)
        good = offer("linux-x64")
        base = "https://dl.runboubou.com"
        for version, change in (("1.2", {}), ("01.2.3", {}), (f"{VERSION}\n", {}), ("1.2.3-$(id)", {}),
                                (VERSION, {"url": good["url"].replace("https", "http")}),
                                (VERSION, {"url": good["url"].replace(".com", ".com.example")}),
                                (VERSION, {"url": f"{base}/latest/BouBou.tar.gz"}),
                                (VERSION, {"url": f"{base}/{VERSION}/../BouBou.tar.gz"}),
                                (VERSION, {"url": f"{base}/{VERSION}/$(id).tar.gz"}),
                                (VERSION, {"url": f"{base}/{VERSION}/BouBou.dmg"}),
                                (VERSION, {"size": 0}), (VERSION, {"size": "1"}),
                                (VERSION, {"sha256": "A" * 64})):
            with self.subTest(version=version, change=change), self.assertRaises(ValueError):
                commands.command("linux-x64", envelope("linux-x64", good | change, version))


if __name__ == "__main__":
    unittest.main()
