"""Render install scripts bound to one signed release and the commands that fetch them.

The native installer independently verifies the current signature, sequence and payload before activation.
"""

import shlex

from windows.signer import SIGNER

DEVELOPER_ID = ("anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] exists "
                "and certificate leaf[field.1.2.840.113635.100.6.1.13] exists")

# Use the same per-account entry points as the native installer, including Mac's
# preference for the personal app. Never run a user's program as root.
MAC_CLI = "Applications/BouBou.app/Contents/MacOS/boubou-cli"
SYSTEM_COMMAND = "/usr/local/bin/boubou"


def launcher(mac):
    path = (f'cli="$HOME/{MAC_CLI}"\n[ -e "$HOME/Applications/BouBou.app" ] || cli="/{MAC_CLI}"'
            if mac else 'cli="$HOME/.local/opt/boubou/boubou"')
    owner = "" if mac else " || ! -O $cli"
    return f"""#!/bin/bash -p
if [[ $EUID == 0 || $HOME != /* || ! -O $HOME ]]; then
    echo "Run BouBou as your own user." >&2
    exit 1
fi
{path}
if [[ ! -x $cli || $cli -ef $0{owner} ]]; then
    echo "Install BouBou for this account at https://runboubou.com/download/" >&2
    exit 127
fi
exec "$cli" "$@"
"""


# Run only this fixed operation with elevated permissions. Create the file in the
# destination directory and link it into place without replacing any existing entry.
REGISTER = """
set -e;
PATH=/usr/bin:/bin;
umask 022;
for folder in /usr/local /usr/local/bin; do
if [[ -L $folder || ( $EUID == 0 && -e $folder && ! -O $folder ) ]]; then exit 1; fi;
done;
mkdir -p /usr/local/bin;
cd -P /usr/local/bin;
[[ ! -e boubou && ! -L boubou ]] || exit 1;
new=$(mktemp .boubou.XXXXXXXX);
trap 'rm -f "$new"' EXIT;
printf %s "$1" > "$new";
chmod 755 "$new";
ln "$new" boubou;
"""

# A pipe cannot change its parent's PATH or inspect that shell's aliases.
# Keep registration optional and the installer, app and data unprivileged.
# Recheck the offer after the download to catch a withdrawal while it was in flight.
# Keep curl's HTTP retry window shorter than the stall timeout. Otherwise curl discards
# partial bytes on a timeout before the installer can request just the missing range.
# Retry interrupted transfers only for the package. A server ignoring Range (33)
# gets one fresh request. Always fetch a complete release record.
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
fetch() { @DOWNLOAD@; };
current() {
fetch "$dir/offer" 65536 "@CHANNEL@" -s --max-time 15 --retry-max-time 15 || fail "@FAILED@";
[ "$(@SHA256SUM@ <"$dir/offer")" = "@OFFER@  -" ] || fail "@STALE@";
};
echo "Downloading BouBou @VERSION@ (@MB@ MB)";
current;
package() { fetch "$file" @SIZE@ "@URL@" --retry-max-time 15 --speed-time 30 "$@"; };
for attempt in 1 2 3 4; do
package -C - && break;
case $? in
33) package || fail "@FAILED@"; break;;
18|28|52|56|92) [ "$attempt" -lt 4 ] || fail "@FAILED@"; sleep "$attempt";;
*) fail "@FAILED@";;
esac;
done;
[ "$(wc -c <"$file")" -eq @SIZE@ ] || fail "The download is incomplete. Try again. Nothing was changed.";
[ "$(@SHA256SUM@ <"$file")" = "@SHA256@  -" ] ||
fail "The download does not match this release. Run the command again. Nothing was changed.";
@OPEN@
current;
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
service="not running";
for delay in 0 .2 .4 .6; do
sleep "$delay";
if [ -f "$cert" ] &&
@CURL@ -qs -o /dev/null --noproxy "*" --max-time 1 --cacert "$cert" https://127.0.0.1:2682/;
then service=running; break; fi;
done;
echo "Local service: $service.";
""" + r"""
found=$(type -P boubou);
shared=@SYSTEM@;
launcher=@LAUNCHER@;
if [ -z "$found" ] && [ "$bin" ] && [ ! -e "$shared" ] && [ ! -L "$shared" ] &&
[ ! -L /usr/local ] && [ ! -L /usr/local/bin ]; then
case ":$PATH:" in *":/usr/local/bin:"*)
register() {
if [ ! -w /usr/local/bin ] && { [ -d /usr/local/bin ] || [ ! -w /usr/local ]; }; then
[ -x /usr/bin/sudo ] || return 1;
echo "Administrator permission is needed to add $shared. You can decline and use the full path.";
set -- /usr/bin/sudo;
fi;
"$@" /bin/bash -pc @REGISTER@ boubou "$launcher" </dev/null;
};
register; found=$(type -P boubou);;
esac;
fi;
echo "Command: $cli";
if [ "$found" -ef "$cli" ] || {
[ "$found" = "$shared" ] && [ -f "$found" ] && [ ! -L "$found" ] &&
{ [ -O "$found" ] || [ "$(/usr/bin/stat @STAT@ "$found")" = 0 ]; } &&
expected=$(printf %s "$launcher" | @SHA256SUM@) && [ "$expected" = "$(@SHA256SUM@ <"$found")" ]; }; then
echo "Try it: boubou run pocket-tts:english_2026-10 \"The first boat leaves at sunrise.\"";
else
if [ "$found" ]; then echo "Another boubou comes first and was left unchanged: $found";
else echo "boubou is not on your PATH. Use the full path below."; fi;
[ -z "$bin" ] || printf 'To use BouBou in this terminal instead: export PATH=%q:$PATH\n' "$bin";
printf 'Try it: %q run pocket-tts:english_2026-10 "The first boat leaves at sunrise."\n' "$cli";
exit 1;
fi;
"""


CURL = '-q --proto =https --tlsv1.2 --connect-timeout 30 --retry 3 -f --progress-bar -H "Cache-Control: no-cache" --max-filesize'

LINUX = {
    "UNMOUNT": "",
    "REQUIRE": """
[ "$(uname -sm)" = "Linux x86_64" ] && getconf GNU_LIBC_VERSION >/dev/null 2>&1 ||
fail "This download needs Linux on x86-64 with glibc. Nothing was changed.";
for tool in curl tar gzip sha256sum; do
command -v $tool >/dev/null || fail "Install $tool, then try again. Nothing was changed.";
done;
""",
    "DOWNLOAD": f'curl {CURL} "$2" "${{@:4}}" -o "$1" "$3"',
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
    "STAT": "-c %u",
}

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
    "DOWNLOAD": f'/usr/bin/curl {CURL} "$2" "${{@:4}}" -o "$1" "$3"',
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
    "STAT": "-f %u",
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
$fetch = { param($file, $limit, $url)
Push-Location -LiteralPath $dir;
try { & "$env:SystemRoot\System32\curl.exe" @CURL_OPTIONS@ $limit @args -o $file $url } finally { Pop-Location };
if ($LASTEXITCODE -ne 0) { throw '@FAILED@' } };
$checkOffer = {
& $fetch 'stable.json' 65536 '@CHANNEL@' '-s' '--max-time' 15 '--retry-max-time' 15;
if ((& $digest (Join-Path $dir 'stable.json')) -ne '@OFFER@') { throw '@STALE@' } };
Write-Host 'Downloading BouBou @VERSION@ (@MB@ MB)';
& $checkOffer;
$package = { & $fetch 'BouBou-Setup.exe' @SIZE@ '@URL@' '--retry-max-time' 15 '--speed-time' 30 @args };
for ($attempt = 1; ; $attempt++) {
try { & $package '-C' '-'; break } catch {
if ($LASTEXITCODE -eq 33) { & $package; break };
if ($attempt -ge 4 -or $LASTEXITCODE -notin 18,28,52,56,92) { throw };
Start-Sleep -Seconds $attempt
} };
if ((Get-Item -LiteralPath $setup).Length -ne @SIZE@) {
throw 'The download is incomplete. Try again. Nothing was changed.' };
if ((& $digest $setup) -ne '@SHA256@') {
throw 'The download does not match this release. Run the command again. Nothing was changed.' };
if (-not (& $signed $setup)) { throw 'Windows could not verify the publisher of BouBou Setup. Nothing was changed.' };
& $checkOffer;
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
6 { throw 'Installation is incomplete. Run BouBou Setup again to recover.' }
7 { throw 'BouBou could not verify this version. Check your connection or get a new installer at runboubou.com/download.' }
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
Write-Host "Try it: $run run pocket-tts:english_2026-10 `"The first boat leaves at sunrise.`"";
$stopped = $null
} catch {
$stopped = $null; $global:LASTEXITCODE = 1; $host.UI.WriteErrorLine('BouBou: ' + $_.Exception.Message)
} finally {
if ($dir) { Remove-Item -LiteralPath $dir -Recurse -Force -ErrorAction SilentlyContinue };
if ($stopped) { $host.UI.WriteErrorLine('BouBou: ' + $stopped) }
} }
"""


def fill(text, values):
    for name, value in values.items():
        text = text.replace(f"@{name}@", value)
    return " ".join(line for line in text.splitlines() if line)


def command(target, version, artifact, offer_sha256):
    """Render only the values checked by release_offer.read against the canonical download paths."""
    url, size, sha256 = artifact["url"], artifact["size"], artifact["sha256"]
    values = {"VERSION": version, "MB": str(-(-size // 1_000_000)), "SIZE": str(size), "SHA256": sha256, "URL": url}
    values.update(CHANNEL="https://dl.runboubou.com/stable.json",
                  FAILED="The download failed. Check your connection and free space, then try again. Nothing was changed.",
                  OFFER=offer_sha256,
                  STALE="Cannot confirm this release. Run the command again or check runboubou.com/download.")
    if target == "windows-x64":
        return fill(WINDOWS, {"CURL_OPTIONS": CURL, "PUBLISHER": SIGNER["publisher"].replace("'", "''"), **values})
    platform = LINUX if target == "linux-x64" else MAC
    script = fill(UNIX, {**platform, **values, "SYSTEM": SYSTEM_COMMAND, "REGISTER": shlex.quote(fill(REGISTER, {}))})
    script = script.replace("@LAUNCHER@", shlex.quote(launcher(platform is MAC)))
    return "/bin/bash -pc " + shlex.quote(script)


def downloads(offer, digest):
    def render(target):
        return command(target, offer["version"], offer["artifacts"][target], digest)

    # Parse the complete case before starting either installer, even when piped into sh.
    # On Linux, sh may be dash. Replace it so Ctrl+C returns to the prompt only after cleanup.
    shell = f"""case "$(uname -s)" in
  Darwin) exec {render("macos-arm64")} ;;
  Linux) exec {render("linux-x64")} ;;
  *) echo "BouBou requires macOS or Linux." >&2; false ;;
esac
"""
    unix = "curl -fsSL https://runboubou.com/install.sh | sh"
    return {
        "offer_sha256": digest,
        "commands": {"macos-arm64": unix, "linux-x64": unix,
                     "windows-x64": "irm https://runboubou.com/install.ps1 | iex"},
        "scripts": {"install.sh": shell, "install.ps1": render("windows-x64") + "\r\n"},
    }
