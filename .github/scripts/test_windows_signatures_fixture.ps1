param([Parameter(Mandatory = $true)][string]$UnsignedDesktop, [Parameter(Mandatory = $true)][string]$Workers)

$ErrorActionPreference = 'Stop'
if ($env:RUNNER_ENVIRONMENT -ne 'github-hosted' -or -not $env:RUNNER_TEMP) {
    throw 'This trust-store fixture is restricted to GitHub-hosted runners.'
}

$id = [guid]::NewGuid().ToString('N')
$dir = Join-Path $env:RUNNER_TEMP "signature-fixture-$id"
$root = $null
$leaf = $null
 try {
    Write-Host 'Creating isolated fixture directory'
    New-Item -ItemType Directory -Path $dir | Out-Null
    Write-Host 'Creating test CA'
    $root = New-SelfSignedCertificate -Subject "CN=BouBou Test CA $id" `
        -Type Custom -CertStoreLocation Cert:\CurrentUser\My -KeyAlgorithm RSA -KeyLength 2048 `
        -HashAlgorithm SHA256 -KeyUsage CertSign, CRLSign, DigitalSignature `
        -TextExtension @('2.5.29.19={critical}{text}ca=1&pathlength=0',
                         '2.5.29.37={text}1.3.6.1.5.5.7.3.3') `
        -NotAfter (Get-Date).AddDays(2)
    Write-Host 'Creating test code-signing certificate'
    # Our real name, so this also checks that release.py spells it as Windows does.
    $publisher = & python -B -c "import sys; sys.path.insert(0, 'desktop/packaging/windows'); import release; print(release.SIGNER['publisher'])"
    if ($LASTEXITCODE -ne 0) { throw "Cannot read the publisher: $LASTEXITCODE" }
    $leaf = New-SelfSignedCertificate -Subject $publisher `
        -CertStoreLocation Cert:\CurrentUser\My -Type CodeSigningCert -Signer $root `
        -KeyAlgorithm RSA -KeyLength 2048 -HashAlgorithm SHA256 `
        -NotAfter (Get-Date).AddDays(1)
    Write-Host 'Checking fixture certificate constraints, issuers, and EKUs'
    $constraints = @($root.Extensions | Where-Object { $_.Oid.Value -eq '2.5.29.19' })
    if ($constraints.Count -ne 1 -or -not $constraints[0].Critical -or
        -not $constraints[0].CertificateAuthority -or
        -not $constraints[0].HasPathLengthConstraint -or $constraints[0].PathLengthConstraint -ne 0) {
        throw 'Test CA must have critical CA basic constraints with path length zero'
    }
    $leafConstraints = @($leaf.Extensions | Where-Object { $_.Oid.Value -eq '2.5.29.19' })
    if ($leafConstraints.Count -gt 1 -or ($leafConstraints.Count -eq 1 -and $leafConstraints[0].CertificateAuthority)) {
        throw 'Test signer must not be a CA'
    }
    if ($root.Issuer -ne $root.Subject -or $leaf.Issuer -ne $root.Subject) {
        throw 'Unexpected fixture certificate issuer'
    }
    foreach ($cert in @($root, $leaf)) {
        $eku = @($cert.Extensions | Where-Object { $_.Oid.Value -eq '2.5.29.37' })
        if ($eku.Count -ne 1 -or $eku[0].EnhancedKeyUsages.Count -ne 1 -or
            $eku[0].EnhancedKeyUsages[0].Value -ne '1.3.6.1.5.5.7.3.3') {
            throw "Unexpected fixture certificate EKU: $($cert.Subject)"
        }
    }
    $rootFile = Join-Path $dir 'root.cer'
    Write-Host 'Exporting test CA'
    Export-Certificate -Cert $root -FilePath $rootFile | Out-Null
    # certutil -f suppresses the root-store confirmation. LocalMachine is used
    # only on the guarded disposable hosted runner, never on a developer host.
    Write-Host 'Importing test CA into LocalMachine Root with certutil -f'
    & certutil.exe -f -addstore Root $rootFile
    if ($LASTEXITCODE -ne 0) { throw "certutil import failed: $LASTEXITCODE" }
    Write-Host 'Preparing unsigned fixture and locating SignTool'
    $fixture = Join-Path $dir 'unsigned-timestamp.exe'
    Copy-Item -LiteralPath $UnsignedDesktop -Destination $fixture
    $sdk = Join-Path ${env:ProgramFiles(x86)} 'Windows Kits\10\bin'
    $tool = Get-ChildItem -Path $sdk -Filter signtool.exe -Recurse |
        Where-Object { $_.Directory.Name -eq 'x64' -and $_.Directory.Parent.Name -match '^10\.' } |
        Sort-Object { [version]$_.Directory.Parent.Name } -Descending | Select-Object -First 1
    if (-not $tool) { throw 'Windows SDK SignTool not found' }
    Write-Host 'Signing fixture without a timestamp'
    & $tool.FullName sign /fd SHA256 /sha1 $leaf.Thumbprint /ac $rootFile $fixture
    if ($LASTEXITCODE -ne 0) { throw "SignTool sign failed: $LASTEXITCODE" }
    $policy = Join-Path $dir 'signer.json'
    @{
        publisher = $publisher
        root_sha256 = (Get-FileHash -LiteralPath $rootFile -Algorithm SHA256).Hash.ToLowerInvariant()
        eku = '1.3.6.1.5.5.7.3.3'
    } | ConvertTo-Json | Set-Content -LiteralPath $policy -Encoding utf8
    Write-Host 'Running no-timestamp native verification'
    & python -u -B .github/scripts/test_windows_signatures.py --native-lane no-timestamp `
        --unsigned-desktop $UnsignedDesktop --no-timestamp-fixture $fixture --no-timestamp-policy $policy
    if ($LASTEXITCODE -ne 0) { throw "Signature tests failed: $LASTEXITCODE" }
    Write-Host 'Signing, packing and verifying a whole Setup'
    & python -u -B .github/scripts/check_windows_release.py $UnsignedDesktop --workers $Workers --signtool $tool.FullName --signer $policy `
        --sign "/fd SHA256 /sha1 $($leaf.Thumbprint) /ac $rootFile /tr http://timestamp.acs.microsoft.com /td SHA256"
    if ($LASTEXITCODE -ne 0) { throw "Signed Setup check failed: $LASTEXITCODE" }
} finally {
    $cleanupErrors = @()
    # Enumerate by the unique issuer of both, as well as avoiding reliance on
    # assignment completing after a certificate was created.
    foreach ($store in @('Cert:\LocalMachine\Root', 'Cert:\CurrentUser\My')) {
        Write-Host "Cleaning test certificates from $store"
        try {
            $certs = @(Get-ChildItem -LiteralPath $store | Where-Object { $_.Issuer -eq "CN=BouBou Test CA $id" })
            foreach ($cert in $certs) {
                try {
                    if ($store -eq 'Cert:\CurrentUser\My') {
                        Remove-Item -LiteralPath $cert.PSPath -DeleteKey -ErrorAction Stop
                    } else {
                        Remove-Item -LiteralPath $cert.PSPath -ErrorAction Stop
                    }
                } catch { $cleanupErrors += $_ }
            }
        } catch { $cleanupErrors += $_ }
    }
    Write-Host 'Removing fixture files'
    try {
        if (Test-Path -LiteralPath $dir) { Remove-Item -LiteralPath $dir -Recurse -Force }
    } catch { $cleanupErrors += $_ }
    if ($cleanupErrors.Count) { throw "Fixture cleanup failed: $($cleanupErrors -join '; ')" }
}
