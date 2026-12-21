param([Parameter(Mandatory = $true)][string]$UnsignedDesktop)

$ErrorActionPreference = 'Stop'
if ($env:RUNNER_ENVIRONMENT -ne 'github-hosted' -or -not $env:RUNNER_TEMP) {
    throw 'This trust-store fixture is restricted to GitHub-hosted runners.'
}

$id = [guid]::NewGuid().ToString('N')
$dir = Join-Path $env:RUNNER_TEMP "signature-fixture-$id"
$root = $null
$leaf = $null
try {
    New-Item -ItemType Directory -Path $dir | Out-Null
    $root = New-SelfSignedCertificate -Subject "CN=BouBou Test CA $id" `
        -CertStoreLocation Cert:\CurrentUser\My -KeyAlgorithm RSA -KeyLength 2048 `
        -HashAlgorithm SHA256 -KeyUsage CertSign, CRLSign, DigitalSignature `
        -TextExtension @('2.5.29.19={critical}{text}ca=1&pathlength=0') `
        -NotAfter (Get-Date).AddDays(2)
    $leaf = New-SelfSignedCertificate -Subject "CN=BouBou Test Signer $id" `
        -CertStoreLocation Cert:\CurrentUser\My -Type CodeSigningCert -Signer $root `
        -KeyAlgorithm RSA -KeyLength 2048 -HashAlgorithm SHA256 `
        -NotAfter (Get-Date).AddDays(1)
    $rootFile = Join-Path $dir 'root.cer'
    Export-Certificate -Cert $root -FilePath $rootFile | Out-Null
    Import-Certificate -FilePath $rootFile -CertStoreLocation Cert:\CurrentUser\Root | Out-Null
    $fixture = Join-Path $dir 'unsigned-timestamp.exe'
    Copy-Item -LiteralPath $UnsignedDesktop -Destination $fixture
    $sdk = Join-Path ${env:ProgramFiles(x86)} 'Windows Kits\10\bin'
    $tool = Get-ChildItem -Path $sdk -Filter signtool.exe -Recurse |
        Where-Object { $_.Directory.Name -eq 'x64' -and $_.Directory.Parent.Name -match '^10\.' } |
        Sort-Object { [version]$_.Directory.Parent.Name } -Descending | Select-Object -First 1
    if (-not $tool) { throw 'Windows SDK SignTool not found' }
    & $tool.FullName sign /fd SHA256 /sha1 $leaf.Thumbprint /ac $rootFile $fixture
    if ($LASTEXITCODE -ne 0) { throw "SignTool sign failed: $LASTEXITCODE" }
    $policy = Join-Path $dir 'signer.json'
    @{
        publisher = "CN=BouBou Test Signer $id"
        issuer_sha256 = (Get-FileHash -LiteralPath $rootFile -Algorithm SHA256).Hash.ToLowerInvariant()
        eku = '1.3.6.1.5.5.7.3.3'
    } | ConvertTo-Json | Set-Content -LiteralPath $policy -Encoding utf8
    & python -B .github/scripts/test_windows_signatures.py --unsigned-desktop $UnsignedDesktop `
        --no-timestamp-fixture $fixture --no-timestamp-policy $policy
    if ($LASTEXITCODE -ne 0) { throw "Signature tests failed: $LASTEXITCODE" }
} finally {
    if ($leaf) { Remove-Item -LiteralPath "Cert:\CurrentUser\My\$($leaf.Thumbprint)" -ErrorAction Continue }
    if ($root) {
        Remove-Item -LiteralPath "Cert:\CurrentUser\Root\$($root.Thumbprint)" -ErrorAction SilentlyContinue
        Remove-Item -LiteralPath "Cert:\CurrentUser\My\$($root.Thumbprint)" -ErrorAction Continue
    }
    if (Test-Path -LiteralPath $dir) { Remove-Item -LiteralPath $dir -Recurse -Force }
}
