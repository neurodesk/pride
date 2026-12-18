<#
.SYNOPSIS
Pack a single-file USB site-kit ZIP for air-gapped Philips PRIDE consoles without rebuilding
or modifying any neurodesk/webapps CLI archive.

.DESCRIPTION
Combines:
  - pride-runner.exe, perl/pride-launch.pl, host dcm2niix.exe (plus VC++ DLLs beside dcm2niix.exe only)
  - Optional site-config.json
  - Ed25519-signed scanner-catalog.json (+ .sig + public key PEM)
  - Any chosen untouched neurodesk/webapps windows-x64.zip archives
  - A self-contained install-site-kit.ps1 installer that invokes `pride-runner.exe install` for each archive

.EXAMPLE
.\scripts\pack-site-kit.ps1 `
    -RunnerExe target\release\pride-runner.exe `
    -Dcm2niixExe dist\dcm2niix\dcm2niix.exe `
    -Catalog scanner-catalog.json `
    -CatalogSig scanner-catalog.json.sig `
    -PubKey neurodesk-scanner.pub.pem `
    -Archive n4-0.1.20261218-windows-x64.zip,bison-0.1.20261218-windows-x64.zip `
    -OutZip dist\pride-site-kit.zip
#>
param(
    [Parameter(Mandatory = $true)]
    [string]$RunnerExe,
    [Parameter(Mandatory = $true)]
    [string[]]$Archive,
    [Parameter(Mandatory = $true)]
    [string]$OutZip,
    [string]$Dcm2niixExe = '',
    [string]$Catalog = '',
    [string]$CatalogSig = '',
    [string]$PubKey = '',
    [string]$SiteConfig = '',
    [switch]$AllowUnverified
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$RepoRoot = Split-Path -Parent $PSScriptRoot
$Trampoline = Join-Path $RepoRoot 'perl\pride-launch.pl'
if (-not (Test-Path -LiteralPath $RunnerExe -PathType Leaf)) { throw "Runner not found: $RunnerExe" }
if (-not (Test-Path -LiteralPath $Trampoline -PathType Leaf)) { throw "Trampoline not found: $Trampoline" }
if (-not $AllowUnverified) {
    foreach ($pair in @(@('Catalog', $Catalog), @('CatalogSig', $CatalogSig), @('PubKey', $PubKey))) {
        if ([string]::IsNullOrWhiteSpace($pair[1]) -or -not (Test-Path -LiteralPath $pair[1] -PathType Leaf)) {
            throw "Missing required -$($pair[0]) file (or pass -AllowUnverified for dev)"
        }
    }
}

$StageDir = Join-Path ([IO.Path]::GetTempPath()) ("pride-site-kit-" + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path (Join-Path $StageDir 'adapter'), (Join-Path $StageDir 'archives'), (Join-Path $StageDir 'trust') | Out-Null

try {
    Copy-Item -LiteralPath $RunnerExe -Destination (Join-Path $StageDir 'adapter\pride-runner.exe') -Force
    Copy-Item -LiteralPath $Trampoline -Destination (Join-Path $StageDir 'adapter\pride-launch.pl') -Force
    foreach ($NoticeFile in @('LICENSE', 'NOTICE', 'THIRD_PARTY_NOTICES.txt')) {
        $NoticePath = Join-Path $RepoRoot $NoticeFile
        if (Test-Path -LiteralPath $NoticePath -PathType Leaf) {
            Copy-Item -LiteralPath $NoticePath -Destination (Join-Path $StageDir $NoticeFile) -Force
        }
    }
    if (-not [string]::IsNullOrWhiteSpace($Dcm2niixExe)) {
        if (-not (Test-Path -LiteralPath $Dcm2niixExe -PathType Leaf)) { throw "dcm2niix.exe not found: $Dcm2niixExe" }
        Copy-Item -LiteralPath $Dcm2niixExe -Destination (Join-Path $StageDir 'adapter\dcm2niix.exe') -Force
    }
    if (-not [string]::IsNullOrWhiteSpace($SiteConfig)) {
        if (-not (Test-Path -LiteralPath $SiteConfig -PathType Leaf)) { throw "SiteConfig not found: $SiteConfig" }
        Copy-Item -LiteralPath $SiteConfig -Destination (Join-Path $StageDir 'adapter\site-config.json') -Force
    }
    if (-not [string]::IsNullOrWhiteSpace($Catalog)) {
        Copy-Item -LiteralPath $Catalog -Destination (Join-Path $StageDir 'trust\scanner-catalog.json') -Force
    }
    if (-not [string]::IsNullOrWhiteSpace($CatalogSig)) {
        Copy-Item -LiteralPath $CatalogSig -Destination (Join-Path $StageDir 'trust\scanner-catalog.json.sig') -Force
    }
    if (-not [string]::IsNullOrWhiteSpace($PubKey)) {
        Copy-Item -LiteralPath $PubKey -Destination (Join-Path $StageDir 'trust\neurodesk-scanner.pub.pem') -Force
    }

    $ArchiveRecords = @()
    foreach ($Arc in $Archive) {
        if (-not (Test-Path -LiteralPath $Arc -PathType Leaf)) { throw "Archive not found: $Arc" }
        $Name = [IO.Path]::GetFileName($Arc)
        Copy-Item -LiteralPath $Arc -Destination (Join-Path $StageDir "archives\$Name") -Force
        $Hash = (Get-FileHash -LiteralPath $Arc -Algorithm SHA256).Hash.ToLowerInvariant()
        $ArchiveRecords += [PSCustomObject]@{
            file = "archives/$Name"
            sha256 = $Hash
            bytes = (Get-Item -LiteralPath $Arc).Length
        }
    }

    $KitManifest = [PSCustomObject]@{
        schemaVersion = 1
        kind = 'pride-site-kit'
        archives = $ArchiveRecords
    }
    $KitManifest | ConvertTo-Json -Depth 4 | Set-Content -LiteralPath (Join-Path $StageDir 'SITE-KIT-MANIFEST.json') -Encoding UTF8

    $InstallScript = @'
param(
    [string]$PrideRoot = 'E:\Research\PRIDE',
    [string]$TrustedPubKey = '',
    [switch]$AllowUnverified,
    [switch]$SkipRamCheck,
    [switch]$SkipSelfCheck,
    [switch]$Force
)
$ErrorActionPreference = 'Stop'
$KitDir = $PSScriptRoot
$Runner = Join-Path $KitDir 'adapter\pride-runner.exe'
$Trampoline = Join-Path $KitDir 'adapter\pride-launch.pl'
$Dcm2niix = Join-Path $KitDir 'adapter\dcm2niix.exe'
$SiteCfg = Join-Path $KitDir 'adapter\site-config.json'
$Catalog = Join-Path $KitDir 'trust\scanner-catalog.json'
$CatalogSig = Join-Path $KitDir 'trust\scanner-catalog.json.sig'
$PubKey = if (-not [string]::IsNullOrWhiteSpace($TrustedPubKey)) { $TrustedPubKey } else { Join-Path $KitDir 'trust\neurodesk-scanner.pub.pem' }
$XmlDir = Join-Path $PrideRoot 'packageconfiguration'
$Manifest = Get-Content -LiteralPath (Join-Path $KitDir 'SITE-KIT-MANIFEST.json') -Raw | ConvertFrom-Json

foreach ($entry in $Manifest.archives) {
    $arcPath = Join-Path $KitDir ($entry.file -replace '/', '\')
    $actualSha = (Get-FileHash -LiteralPath $arcPath -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($entry.sha256 -and ($actualSha -ne $entry.sha256.ToLowerInvariant())) {
        throw "Site kit archive digest mismatch for $($entry.file): expected $($entry.sha256), got $actualSha"
    }
    $args = @('install', $arcPath, '--install-root', $PrideRoot, '--xml-dir', $XmlDir, '--trampoline', $Trampoline)
    if (Test-Path -LiteralPath $Dcm2niix -PathType Leaf) { $args += @('--dcm2niix', $Dcm2niix) }
    if (Test-Path -LiteralPath $SiteCfg -PathType Leaf) { $args += @('--site-config', $SiteCfg) }
    if ($AllowUnverified) {
        $args += '--allow-unverified'
    } else {
        if (-not (Test-Path -LiteralPath $PubKey -PathType Leaf)) {
            throw "Missing trusted Ed25519 public key ($PubKey). Pass -TrustedPubKey <path> or -AllowUnverified for dev."
        }
        $args += @('--catalog', $Catalog, '--catalog-sig', $CatalogSig, '--pubkey', $PubKey)
    }
    if ($SkipRamCheck) { $args += '--skip-ram-check' }
    if ($SkipSelfCheck) { $args += '--skip-self-check' }
    if ($Force) { $args += '--force' }
    & $Runner @args
    if ($LASTEXITCODE -ne 0) { throw "pride-runner install failed for $($entry.file) (exit $LASTEXITCODE)" }
}
Write-Host "Installed $($Manifest.archives.Count) neurodesk/webapps archive(s) into $PrideRoot."
'@
    Set-Content -LiteralPath (Join-Path $StageDir 'install-site-kit.ps1') -Value $InstallScript -Encoding UTF8

    $OutParent = Split-Path -Parent ([IO.Path]::GetFullPath($OutZip))
    if (-not (Test-Path -LiteralPath $OutParent)) { New-Item -ItemType Directory -Path $OutParent -Force | Out-Null }
    if (Test-Path -LiteralPath $OutZip) { Remove-Item -LiteralPath $OutZip -Force }
    Compress-Archive -Path (Join-Path $StageDir '*') -DestinationPath $OutZip -CompressionLevel Optimal
    $OutHash = (Get-FileHash -LiteralPath $OutZip -Algorithm SHA256).Hash.ToLowerInvariant()
    Set-Content -LiteralPath ($OutZip + '.sha256') -Value "$OutHash  $([IO.Path]::GetFileName($OutZip))" -Encoding ASCII
    Write-Host "Packed PRIDE site kit: $OutZip (sha256=$OutHash)"
} finally {
    if (Test-Path -LiteralPath $StageDir) { Remove-Item -LiteralPath $StageDir -Recurse -Force }
}
