# Install read-only under C:\ProgramData\BouBouCUDA. The on-demand task runs
# this same file without arguments as a separate non-administrator account.
param([ValidatePattern('^[0-9a-f]{40}$')][string]$Commit)
$ErrorActionPreference = 'Stop'
$account = Get-LocalUser -Name BouBouCUDA
$work = "$PSScriptRoot\work"
$tools = "$PSScriptRoot\tools"
$request = "$PSScriptRoot\request.txt"
if ($Commit) {
    $task = Get-ScheduledTask -TaskPath '\' -TaskName BouBouCUDA -ErrorAction SilentlyContinue
    if (!$task -or $task.State -ne 'Ready') { exit 75 }
    if ($task.Actions.Count -ne 1 -or $task.Actions[0].Execute -ne "$tools\pwsh\pwsh.exe" -or
        $task.Actions[0].Arguments -ne "-NoProfile -NonInteractive -File $PSCommandPath") {
        throw 'Unexpected CUDA task command'
    }
    $id = "$Commit $([guid]::NewGuid())"
    # The batch account has no interactive proxy settings or credentials.
    $network = Get-ItemProperty 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Internet Settings' -ErrorAction SilentlyContinue
    if ($network.ProxyEnable -and $network.ProxyServer -match '^127[.]0[.]0[.]1:[0-9]+$') {
        $id += " $($network.ProxyServer)"
    }
    Set-Content -LiteralPath $request -Value $id -Encoding ascii
    $timer = [Diagnostics.Stopwatch]::StartNew()
    Start-ScheduledTask -InputObject $task
    do {
        Start-Sleep 2
        if ($timer.Elapsed.TotalMinutes -ge 40) {
            Stop-ScheduledTask -InputObject $task
            exit 124
        }
        $state = (Get-ScheduledTask -TaskPath '\' -TaskName BouBouCUDA).State
    } while ($state -in 'Running', 'Queued')
    if (($task | Get-ScheduledTaskInfo).LastTaskResult -ne 0) { throw 'CUDA build failed' }
    $output = "$work\output"
    if ((Get-Content "$output\id.txt" -Raw).Trim() -cne $id) { throw 'Stale CUDA worker' }
    $file = [IO.File]::OpenRead("$output\boubou-llama.exe")
    try { $file.CopyTo([Console]::OpenStandardOutput()) } finally { $file.Dispose() }
    exit 0
}

$user = [Security.Principal.WindowsIdentity]::GetCurrent()
if ($user.User -ne $account.SID -or [Security.Principal.WindowsPrincipal]::new($user).IsInRole(
        [Security.Principal.WindowsBuiltInRole]::Administrator)) { throw 'Wrong CUDA account' }
$PSNativeCommandUseErrorActionPreference = $true
$env:PATH = "$tools\python;$tools\rust\bin;$tools\git\cmd;$tools\cmake\bin;$tools;$env:PATH"
$env:LIBCLANG_PATH = $tools
$env:CARGO_HOME = "$work\cargo"
$env:TEMP = $env:TMP = "$work\tmp"
New-Item -ItemType Directory -Force $env:TEMP | Out-Null
if ((rustc -V) -notlike 'rustc 1.101.0 *') { throw 'Unexpected Rust toolchain' }
$env:CCACHE_DIR = "$work\ccache"
$env:CCACHE_MAXSIZE = '1G'
$env:GIT_TERMINAL_PROMPT = '0'
$id = (Get-Content -LiteralPath $request -Raw).Trim()
$Commit, $nonce, $proxy = $id -split ' '
if ($proxy) { $env:HTTPS_PROXY = "http://$proxy" }
Set-Location $work
# Keep paths stable for nvcc. Only the isolated compiler cache survives a checkout.
if (Test-Path source) { Remove-Item -Recurse -Force source }
if (Test-Path output) { Remove-Item -Recurse -Force output }
git init --quiet source
Set-Location source
git fetch --quiet --depth=1 --no-tags https://github.com/runboubou/boubou.git $Commit
git -c core.autocrlf=false checkout --quiet --detach FETCH_HEAD
if ((git rev-parse HEAD) -cne $Commit) { throw 'Wrong CUDA source' }
. ./.github/scripts/windows_toolchain.ps1
python -B desktop/packaging/windows/runtime.py cuda "$work\output"
Set-Content -LiteralPath "$work\output\id.txt" -Value $id -Encoding ascii
