"""Generate the one-paste install command for a verified release offer.

Each command is a single line for the user's interactive shell. It leaves no variables behind and changes only that
shell's PATH. Refuse a stale paste before executing downloaded code. The installer independently
verifies the current signature, sequence and payload before activation.
"""

import base64
import hashlib
import json
import re
import shlex

from windows.signer import SIGNER

NUMBER = r"(?:0|[1-9][0-9]*)"
LABEL = rf"(?:{NUMBER}|[0-9]*[A-Za-z-][0-9A-Za-z-]*)"
SEMVER = re.compile(rf"{NUMBER}\.{NUMBER}\.{NUMBER}(?:-{LABEL}(?:\.{LABEL})*)?(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?")
# No empty or dot-only path segments, escapes, queries or fragments.
URL = re.compile(r"https://dl\.runboubou\.com(?:/[0-9A-Za-z_+-][0-9A-Za-z._+-]*)+")
SHA256 = re.compile(r"[0-9a-f]{64}")

DEVELOPER_ID = ("anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] exists "
                "and certificate leaf[field.1.2.840.113635.100.6.1.13] exists")

# A clean Bash runs the steps, so the caller's aliases, functions and options cannot change them. The caller passes what
# `boubou` means there, because only its own shell knows. Neither script contains a single quote.
UNIX = """
umask 077; dir=;
fail() { echo "BouBou: $*" >&2; exit 1; };
clean() { trap "" HUP INT TERM; @UNMOUNT@ [ -z "$dir" ] || rm -rf "$dir"; };
trap clean EXIT;
trap "echo; echo \\"BouBou: Cancelled. Nothing was changed.\\" >&2; exit 130" HUP INT TERM;
[ "$(id -u)" -ne 0 ] || fail "Use your own account, without sudo or root. Nothing was changed.";
@REQUIRE@
dir=$(mktemp -d "$HOME/.boubou-install.XXXXXX") || fail "Cannot write to your home folder. Nothing was changed.";
file=$dir/download;
echo "Downloading BouBou @VERSION@ (@MB@ MB)";
fetch() { @DOWNLOAD@; };
fetch "$file" @SIZE@ "@URL@" || fail "The download failed. Check your connection and free space, then try again. Nothing was changed.";
[ "$(wc -c <"$file")" -eq @SIZE@ ] || fail "The download is incomplete. Try again. Nothing was changed.";
[ "$(@SHA256SUM@ <"$file")" = "@SHA256@  -" ] ||
fail "The download does not match this release. Copy a new command from runboubou.com/download. Nothing was changed.";
@OPEN@
fetch "$dir/offer" 65536 "@CHANNEL@" && [ "$(@SHA256SUM@ <"$dir/offer")" = "@OFFER@  -" ] &&
[ "$(date +%s)" -lt @EXPIRES@ ] || fail "@STALE@";
echo "Installing BouBou";
trap : HUP INT TERM;
"$app" --install --silent </dev/null; status=$?;
case $status in
0) ;;
129|130|143) echo "BouBou: Installation was cancelled." >&2; exit $status;;
*) echo "BouBou: Installation did not finish (code $status)." >&2; exit $status;;
esac;
@FIND@
version=$("$cli" --version </dev/null) && [ "${version#boubou }" != "$version" ] ||
fail "BouBou was installed, but its command did not start: $cli";
version=${version#boubou };
echo "BouBou $version is installed.";
[ "$version" = "@VERSION@" ] || echo "This command offered @VERSION@.";
cert=$HOME/.boubou/serve/127.0.0.1/certificate.pem;
if ! command -v @CURL@ >/dev/null; then echo "Local service: not checked, because curl is missing.";
else
service="not running";
for delay in 0 .2 .4 .6; do
sleep "$delay";
if [ -f "$cert" ] &&
@CURL@ -qs -o /dev/null --noproxy "*" --max-time 1 --cacert "$cert" https://127.0.0.1:2682/;
then service=running; break; fi;
done;
echo "Local service: $service."; fi;
fix=;
if [ "$bin" ]; then
fix="export PATH=\\"$bin:\\$PATH\\"";
case ":$PATH:" in *":$bin:"*) ;; *) PATH=$PATH:$bin;; esac;
fi;
found=$(type -P boubou);
[ "$found" -ef "$cli" ] && fix=;
case $1 in
alias*) found="a shell alias"; fix="unalias boubou${fix:+; $fix}";;
boubou) found="a shell function"; fix="unset -f boubou${fix:+; $fix}";;
esac;
[ "$bin" ] || fix=;
run=boubou;
if ! [ "$found" -ef "$cli" ]; then
run="\\"$cli\\"";
if [ "$found" ]; then echo "Another boubou comes first and was left unchanged: $found";
[ -z "$fix" ] || echo "To use BouBou in this terminal instead: $fix";
else echo "boubou is not on your PATH. Use the full path below."; fi;
fi;
echo "Command: $cli";
echo "Try it: $run run qwen3.5:2b \\"Hello\\"";
"""

# After success only. It never puts someone else's `boubou` on the PATH.
UNIX_CALLER = """
/bin/bash -pc @SCRIPT@ boubou "$(command -v boubou)" && {
@EXPORT@
hash -r; }
"""


def export(bin, program):
    linked = f'[ "$HOME/{bin}/boubou" -ef "{program}" ]'
    return (f'if {linked}; then case ":$PATH:" in *":$HOME/{bin}:"*) ;; '
            f'*) export PATH="$PATH:$HOME/{bin}";; esac; fi;\n')


CURL = '-q --proto =https --tlsv1.2 --connect-timeout 30 --retry 3 -f --progress-bar -H "Cache-Control: no-cache" --max-filesize'

LINUX = {
    "UNMOUNT": "",
    "REQUIRE": """
[ "$(uname -sm)" = "Linux x86_64" ] && getconf GNU_LIBC_VERSION >/dev/null 2>&1 ||
fail "This download needs Linux on x86-64 with glibc. Nothing was changed.";
for tool in tar gzip sha256sum; do
command -v $tool >/dev/null || fail "Install $tool, then try again. Nothing was changed.";
done;
command -v curl >/dev/null || command -v wget >/dev/null ||
fail "Install curl or wget, then try again. Nothing was changed.";
""",
    "DOWNLOAD": f"""
if command -v curl >/dev/null; then curl {CURL} "$2" -o "$1" "$3";
else wget --no-config --no-cache --max-redirect=0 --timeout=30 --tries=3 -O "$1" "$3"; fi
""",
    "SHA256SUM": "sha256sum",
    "OPEN": """
tar -xzf "$file" -C "$dir" || fail "Cannot unpack BouBou. Check free space, then try again. Nothing was changed.";
app=$dir/BouBou/BouBou;
""",
    "FIND": """
cli=$HOME/.local/opt/boubou/boubou;
[ -f "$cli" ] && [ -O "$cli" ] || fail "The installer finished, but its command is missing: $cli";
bin=$HOME/.local/bin; [ "$bin/boubou" -ef "$cli" ] || bin=;
""",
    "CURL": "curl",
    "EXPORT": export(".local/bin", "$HOME/.local/opt/boubou/boubou"),
}

MAC_CLI = "Applications/BouBou.app/Contents/MacOS/boubou-cli"
# The verified image names the team. The app and the installed command must have the same one. The installer links the
# command in one of two folders (desktop/unix_path.rs). A link to anything else, such as an older command, does not count.
MAC = {
    "UNMOUNT": """
if [ -e "$dir/mount/BouBou.app" ]; then
/usr/sbin/diskutil eject "$dir/mount" >/dev/null || /usr/bin/hdiutil detach -quiet -force "$dir/mount";
fi;
""",
    "REQUIRE": """
[ "$(/usr/sbin/sysctl -n hw.optional.arm64 2>/dev/null)" = 1 ] &&
[ "$(/usr/bin/sw_vers -productVersion | cut -d. -f1)" -ge 15 ] ||
fail "This download needs a Mac with Apple silicon and macOS 15 or later. Nothing was changed.";
""",
    "DOWNLOAD": f'/usr/bin/curl {CURL} "$2" -o "$1" "$3"',
    "SHA256SUM": "/usr/bin/shasum -a 256",
    "OPEN": f"""
signed="={DEVELOPER_ID}";
/usr/bin/codesign --verify --strict -R "$signed" "$file" &&
/usr/sbin/spctl --assess --type open --context context:primary-signature "$file" ||
fail "Apple could not verify the disk image. Nothing was changed.";
team=$(/usr/bin/codesign -dv "$file" 2>&1 | sed -n "s/^TeamIdentifier=//p");
signed="$signed and certificate leaf[subject.OU] = \\"$team\\"";
mkdir "$dir/mount" &&
/usr/bin/hdiutil attach -quiet -readonly -nobrowse -noautoopen -mountpoint "$dir/mount" "$file" </dev/null ||
fail "Cannot open the disk image. Nothing was changed.";
app=$dir/mount/BouBou.app;
/usr/bin/codesign --verify --deep --strict -R "$signed and identifier \\"ai.entropy.boubou\\"" "$app" &&
/usr/sbin/spctl --assess --type execute "$app" || fail "Apple could not verify BouBou. Nothing was changed.";
app=$app/Contents/MacOS/BouBou;
""",
    "FIND": """
bundle="$HOME/Applications/BouBou.app";
[ -e "$bundle" ] || bundle=/Applications/BouBou.app;
cli=$bundle/Contents/MacOS/boubou-cli;
[ ! -L "$bundle" ] && /usr/bin/codesign --verify --deep --strict
-R "$signed and identifier \\"ai.entropy.boubou\\"" "$bundle" 2>/dev/null &&
/usr/bin/codesign --verify --strict -R "$signed" "$cli" 2>/dev/null ||
fail "The installer finished, but its command is missing or not signed by BouBou.";
bin=;
for folder in "$HOME/.local/bin" "$HOME/bin"; do
if [ "$folder/boubou" -ef "$cli" ]; then bin=$folder; break; fi;
done;
""",
    "CURL": "/usr/bin/curl",
    "EXPORT": ('if [ -e "$HOME/Applications/BouBou.app" ]; then '
               + "".join(export(bin, f"$HOME/{MAC_CLI}") for bin in (".local/bin", "bin"))
               + 'else ' + "".join(export(bin, f"/{MAC_CLI}") for bin in (".local/bin", "bin")) + 'fi;'),
}

# Setup is silent, so its exit codes (desktop/windows/setup.rs) get their messages here. WaitForExit waits for Setup
# alone, while Start-Process -Wait would also wait for the tray. Reading Handle keeps ExitCode available afterwards.
# curl.exe cannot take every non-ASCII path, so it runs in the folder.
WINDOWS = r"""
& {
$ErrorActionPreference = 'Stop'; $dir = $null; $stopped = 'Cancelled. Nothing was changed.';
$digest = { param($file) $sha = [Security.Cryptography.SHA256]::Create();
$stream = [IO.File]::OpenRead($file);
try { [BitConverter]::ToString($sha.ComputeHash($stream)).Replace('-', '') }
finally { $stream.Dispose(); $sha.Dispose() } };
$signed = { param($file) $s = Get-AuthenticodeSignature -LiteralPath $file;
$s.Status -eq 'Valid' -and $s.SignerCertificate.Subject -ceq '@PUBLISHER@' };
try {
if ($env:PROCESSOR_ARCHITECTURE -ne 'AMD64' -or [Environment]::OSVersion.Version.Build -lt 22000) {
throw 'This download needs 64-bit PowerShell on Windows 11 x64. Nothing was changed.' };
$dir = Join-Path $env:LOCALAPPDATA ('BouBou-Setup-' + [guid]::NewGuid());
$null = New-Item -ItemType Directory -Path $dir;
$setup = Join-Path $dir 'BouBou-Setup.exe';
Write-Host 'Downloading BouBou @VERSION@ (@MB@ MB)';
Push-Location -LiteralPath $dir;
try { & "$env:SystemRoot\System32\curl.exe" @CURL_OPTIONS@ @SIZE@ -o BouBou-Setup.exe '@URL@' } finally { Pop-Location };
if ($LASTEXITCODE -ne 0) {
throw 'The download failed. Check your connection and free space, then try again. Nothing was changed.' };
if ((Get-Item -LiteralPath $setup).Length -ne @SIZE@) {
throw 'The download is incomplete. Try again. Nothing was changed.' };
if ((& $digest $setup) -ne '@SHA256@') {
throw 'The download does not match this release. Copy a new command from runboubou.com/download. Nothing was changed.' };
if (-not (& $signed $setup)) { throw 'Windows could not verify the publisher of BouBou Setup. Nothing was changed.' };
Push-Location -LiteralPath $dir;
try { & "$env:SystemRoot\System32\curl.exe" @CURL_OPTIONS@ 65536 -o stable.json '@CHANNEL@' } finally { Pop-Location };
if ($LASTEXITCODE -ne 0 -or [DateTimeOffset]::UtcNow.ToUnixTimeSeconds() -ge @EXPIRES@ -or
(& $digest (Join-Path $dir 'stable.json')) -ne '@OFFER@') { throw '@STALE@' };
Write-Host 'Installing BouBou';
$stopped = 'Stopped after Setup started. Run the command again to check the installation.';
$process = Start-Process -FilePath $setup -ArgumentList '--silent' -PassThru; $null = $process.Handle;
$process.WaitForExit();
switch ($process.ExitCode) {
0 { }
1 { throw 'A game is using BouBou. Close the game, then try again. Nothing was changed.' }
2 { throw 'BouBou is in use. Finish active tasks or stop boubou serve, then try again.' }
3 { throw 'BouBou could not be installed. Close open BouBou folders and files, or restart Windows. Then try again. Nothing was changed.' }
4 { throw 'The new version did not start. You have the version from before.' }
5 { throw 'BouBou did not start on this PC, so Setup removed it again.' }
6 { throw 'BouBou could not finish. Restart Windows. It then brings back the version from before.' }
7 { throw 'BouBou could not verify this version. Connect to the internet and try again.' }
8 { throw 'Open BouBou as a regular user and try again.' }
9 { throw 'Setup cannot identify %LOCALAPPDATA%\BouBouApp. Close BouBou, rename that folder to keep its files, then run Setup again.' }
10 { throw '@STALE@' }
default { throw "Installation did not finish (code $($process.ExitCode))." }
};
$bin = Join-Path $env:LOCALAPPDATA 'BouBou\bin'; $cli = Join-Path $bin 'boubou.exe';
$current = Join-Path $env:LOCALAPPDATA 'BouBouApp\current';
if (-not (Test-Path -LiteralPath $cli -PathType Leaf) -or -not (& $signed $cli) -or
(& $digest $cli) -ne (& $digest (Join-Path $current 'boubou-launcher.exe'))) {
$bin = $null; $cli = Join-Path $current 'boubou-cli.exe';
if (-not (& $signed $cli)) { throw "Setup finished, but Windows could not verify the installed command: $cli" } };
$version = [string](& $cli --version);
if ($LASTEXITCODE -ne 0 -or -not $version.StartsWith('boubou ')) {
throw "BouBou was installed, but its command did not start: $cli" };
$version = $version.Substring(7);
Write-Host "BouBou $version is installed.";
if ($version -cne '@VERSION@') { Write-Host 'This command offered @VERSION@.' };
$cert = Join-Path $env:LOCALAPPDATA 'BouBou\serve\127.0.0.1\certificate.pem';
$service = 'not running';
foreach ($ms in 0,200,400,600) {
Start-Sleep -Milliseconds $ms;
if (Test-Path -LiteralPath $cert -PathType Leaf) {
Push-Location -LiteralPath ([IO.Path]::GetDirectoryName($cert));
try { & "$env:SystemRoot\System32\curl.exe" -qs -o NUL --noproxy "*" --max-time 1 --cacert certificate.pem https://127.0.0.1:2682/ } finally { Pop-Location };
if ($LASTEXITCODE -eq 0) { $service = 'running'; break } } };
Write-Host "Local service: $service."; $global:LASTEXITCODE = 0;
if ($bin -and ($env:Path -split ';') -notcontains $bin) { $env:Path = $env:Path.TrimEnd(';') + ';' + $bin };
$found = Get-Command boubou -ErrorAction SilentlyContinue | Select-Object -First 1; $run = 'boubou';
if (-not $found -or $found.Source -ne $cli) {
$quoted = "'" + $cli.Replace("'", "''") + "'";
$run = "& $quoted";
Write-Host 'Another boubou comes first and was left unchanged.';
Write-Host "To use BouBou in this window instead: Set-Alias boubou $quoted -Scope Global -Force" };
Write-Host "Command: $cli";
Write-Host "Try it: $run run pocket-tts:english_2026-10 `"Hello`"";
$stopped = $null
} catch {
$stopped = $null; $global:LASTEXITCODE = 1; $host.UI.WriteErrorLine('BouBou: ' + $_.Exception.Message)
} finally {
if ($dir) { Remove-Item -LiteralPath $dir -Recurse -Force -ErrorAction SilentlyContinue };
if ($stopped) { $host.UI.WriteErrorLine('BouBou: ' + $stopped) }
} }
"""

SUFFIXES = {"macos-arm64": ".dmg", "linux-x64": ".tar.gz", "windows-x64": ".exe"}


def fill(text, values):
    for name, value in values.items():
        text = text.replace(f"@{name}@", value)
    return " ".join(line for line in text.splitlines() if line)


def command(target, verified_envelope):
    """Pass the exact stable.json bytes after the release authority has verified their signature."""
    if len(verified_envelope) > 65536:
        raise ValueError("The signed release offer exceeds the installer limit")
    envelope = json.loads(verified_envelope)
    if not envelope.get("signature"):
        raise ValueError("The release offer needs a signature")
    signed = envelope["signed"]
    offer = json.loads(base64.urlsafe_b64decode(signed + "==="))
    version, expires, artifact = offer["version"], offer["expires"], offer["artifacts"][target]
    url, size, sha256 = artifact["url"], artifact["size"], artifact["sha256"]
    payload = artifact["payload_sha256"]
    if not SHA256.fullmatch(payload) or (target == "windows-x64" and payload != sha256):
        raise ValueError("Invalid release payload digest")
    if (type(offer.get("sequence")) is not int or offer["sequence"] <= 0
            or type(expires) is not int or expires <= 0
            or any(digest in offer["withdrawn"] for digest in (sha256, payload))):
        raise ValueError("Unavailable release offer")
    if not SEMVER.fullmatch(version):
        raise ValueError(f"Not a SemVer version: {version!r}")
    if not URL.fullmatch(url) or not url.endswith(SUFFIXES[target]):
        raise ValueError(f"Not a BouBou download for {target}: {url!r}")
    if type(size) is not int or size <= 0 or not SHA256.fullmatch(sha256):
        raise ValueError("The artifact needs its size in bytes and lowercase SHA-256")
    if version not in url and sha256 not in url:
        raise ValueError(f"An immutable URL names its version or SHA-256: {url!r}")
    values = {"VERSION": version, "MB": str(-(-size // 1_000_000)), "SIZE": str(size), "SHA256": sha256, "URL": url}
    values.update(CHANNEL="https://dl.runboubou.com/stable.json", EXPIRES=str(expires),
                  OFFER=hashlib.sha256(verified_envelope).hexdigest(),
                  STALE="Cannot confirm this release. Copy a fresh command from runboubou.com/download.")
    if target == "windows-x64":
        return fill(WINDOWS, {"CURL_OPTIONS": CURL, "PUBLISHER": SIGNER["publisher"].replace("'", "''"), **values})
    platform = LINUX if target == "linux-x64" else MAC
    script = fill(UNIX, {**platform, **values})
    return fill(UNIX_CALLER, {"EXPORT": platform["EXPORT"], "SCRIPT": shlex.quote(script)})
