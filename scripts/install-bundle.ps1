<#
.SYNOPSIS
Verify and atomically install (or upgrade with rollback) an offline Neurodesk PRIDE bundle onto a
Philips PRIDE host directory (default: `E:\Research\PRIDE`).

.DESCRIPTION
1. Runs `verify-bundle.ps1` against the extracted `-Bundle` directory (confirming `BUNDLE-MANIFEST.txt`
   SHA-256 integrity, required license/notice files, no symbolic links/junctions, and XML sync).
2. Rejects symbolic links or junctions on `-PrideRoot`, `<PrideRoot>\<install_dir>`, and
   `<PrideRoot>\packageconfiguration`.
3. Stages the new `<install_dir>` inside a private sibling folder under `-PrideRoot`, swaps any
   existing `<install_dir>` to a backup folder, installs `<App>.xml` into `packageconfiguration\`,
   and runs `pride-runner.exe self-check --manifest <installed>\app.toml`.
4. If copying, XML installation, or `self-check` fails, automatically rolls back to the previous
   `<install_dir>` and XML file before rethrowing.

.EXAMPLE
.\scripts\install-bundle.ps1 -Bundle .\bundle -PrideRoot E:\Research\PRIDE
#>
param(
    [Parameter(Mandatory = $true)]
    [string]$Bundle,
    [string]$PrideRoot = 'E:\Research\PRIDE',
    [switch]$SkipRamCheck
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

function Resolve-PSProviderPath([string]$RawPath) {
    if ([string]::IsNullOrWhiteSpace($RawPath)) {
        throw 'Path argument must not be empty'
    }
    $Unresolved = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($RawPath)
    return [IO.Path]::GetFullPath($Unresolved)
}

function Assert-NoReparsePointInPath([string]$FullPath, [string]$Label) {
    $Current = $FullPath.TrimEnd('\', '/')
    if ([string]::IsNullOrEmpty($Current)) { return }
    $Root = [IO.Path]::GetPathRoot($FullPath)
    while ($Current -and $Current.Length -gt $Root.TrimEnd('\', '/').Length) {
        if (Test-Path -LiteralPath $Current) {
            $Item = Get-Item -LiteralPath $Current -Force
            if (($Item.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
                throw "Refusing symbolic link or junction in $Label path: $Current"
            }
        }
        $Parent = Split-Path -Parent $Current
        if ([string]::IsNullOrEmpty($Parent) -or $Parent -eq $Current) { break }
        $Current = $Parent
    }
}

$BundleFull = Resolve-PSProviderPath $Bundle
$PrideRootFull = Resolve-PSProviderPath $PrideRoot
$VerifyScript = Join-Path $PSScriptRoot 'verify-bundle.ps1'

if (-not (Test-Path -LiteralPath $BundleFull -PathType Container)) {
    throw "Extracted bundle directory not found: $BundleFull"
}
Assert-NoReparsePointInPath $BundleFull 'bundle'
Assert-NoReparsePointInPath $PrideRootFull 'PRIDE root'

if (-not (Test-Path -LiteralPath $VerifyScript -PathType Leaf)) {
    throw "Required verifier script not found alongside install-bundle.ps1: $VerifyScript"
}
& $VerifyScript -Bundle $BundleFull

# Identify the unique package directory and PRIDE XML inside the verified bundle.
$PkgDirs = @(Get-ChildItem -LiteralPath $BundleFull -Directory |
    Where-Object { -not [String]::Equals($_.Name, 'packageconfiguration', [StringComparison]::OrdinalIgnoreCase) })
if ($PkgDirs.Count -ne 1) {
    throw "Expected exactly 1 package directory inside $BundleFull; found $($PkgDirs.Count)"
}
$SrcPkgDir = $PkgDirs[0]
$InstallDirName = $SrcPkgDir.Name

$SrcCfgDir = Join-Path $BundleFull 'packageconfiguration'
$SrcXmlFiles = @(Get-ChildItem -LiteralPath $SrcCfgDir -File -Filter '*.xml')
if ($SrcXmlFiles.Count -ne 1) {
    throw "Expected exactly 1 XML file inside $SrcCfgDir; found $($SrcXmlFiles.Count)"
}
$SrcXml = $SrcXmlFiles[0]

[void][IO.Directory]::CreateDirectory($PrideRootFull)
$TargetCfgDir = Join-Path $PrideRootFull 'packageconfiguration'
[void][IO.Directory]::CreateDirectory($TargetCfgDir)

$TargetPkgDir = Join-Path $PrideRootFull $InstallDirName
$TargetXmlPath = Join-Path $TargetCfgDir $SrcXml.Name
Assert-NoReparsePointInPath $TargetPkgDir 'target package directory'
Assert-NoReparsePointInPath $TargetCfgDir 'target packageconfiguration directory'
Assert-NoReparsePointInPath $TargetXmlPath 'target XML file'

$Nonce = [Guid]::NewGuid().ToString('N')
$StagePkgDir = Join-Path $PrideRootFull (".install-stage-$InstallDirName-$Nonce")
$BackupPkgDir = Join-Path $PrideRootFull (".install-backup-$InstallDirName-$Nonce")
$BackupXmlPath = Join-Path $TargetCfgDir (".install-backup-$($SrcXml.Name)-$Nonce")

$HadPrevPkg = $false
$HadPrevXml = $false
$SwappedPkg = $false
$SwappedXml = $false

try {
    Copy-Item -LiteralPath $SrcPkgDir.FullName -Destination $StagePkgDir -Recurse

    if (Test-Path -LiteralPath $TargetPkgDir) {
        $HadPrevPkg = $true
        Move-Item -LiteralPath $TargetPkgDir -Destination $BackupPkgDir
    }
    Move-Item -LiteralPath $StagePkgDir -Destination $TargetPkgDir
    $SwappedPkg = $true

    if (Test-Path -LiteralPath $TargetXmlPath) {
        $HadPrevXml = $true
        Copy-Item -LiteralPath $TargetXmlPath -Destination $BackupXmlPath
    }
    Copy-Item -LiteralPath $SrcXml.FullName -Destination $TargetXmlPath -Force
    $SwappedXml = $true

    $InstalledRunner = Join-Path $TargetPkgDir 'pride-runner.exe'
    $InstalledManifest = Join-Path $TargetPkgDir 'app.toml'
    $SelfCheckArgs = @('self-check', '--manifest', $InstalledManifest)
    if ($SkipRamCheck) {
        $SelfCheckArgs += '--skip-ram-check'
    }
    & $InstalledRunner @SelfCheckArgs
    if ($LASTEXITCODE -ne 0) {
        throw "Installed package self-check failed with exit code $LASTEXITCODE"
    }

    if ($HadPrevPkg -and (Test-Path -LiteralPath $BackupPkgDir)) {
        Remove-Item -LiteralPath $BackupPkgDir -Recurse -Force
    }
    if ($HadPrevXml -and (Test-Path -LiteralPath $BackupXmlPath)) {
        Remove-Item -LiteralPath $BackupXmlPath -Force
    }

    Write-Host "Installed $InstallDirName cleanly into $TargetPkgDir and registered $TargetXmlPath (self-check passed)."
}
catch {
    $InstallErr = $_
    Write-Warning "Installation failed ($($InstallErr.Exception.Message)); rolling back..."
    if ($SwappedXml) {
        if ($HadPrevXml -and (Test-Path -LiteralPath $BackupXmlPath)) {
            Move-Item -LiteralPath $BackupXmlPath -Destination $TargetXmlPath -Force -ErrorAction SilentlyContinue
        } elseif (Test-Path -LiteralPath $TargetXmlPath) {
            Remove-Item -LiteralPath $TargetXmlPath -Force -ErrorAction SilentlyContinue
        }
    }
    if ($SwappedPkg -or $HadPrevPkg) {
        if ($SwappedPkg -and (Test-Path -LiteralPath $TargetPkgDir)) {
            Remove-Item -LiteralPath $TargetPkgDir -Recurse -Force -ErrorAction SilentlyContinue
        }
        if ($HadPrevPkg -and (Test-Path -LiteralPath $BackupPkgDir) -and -not (Test-Path -LiteralPath $TargetPkgDir)) {
            Move-Item -LiteralPath $BackupPkgDir -Destination $TargetPkgDir -ErrorAction SilentlyContinue
        }
    }
    if (Test-Path -LiteralPath $StagePkgDir) {
        Remove-Item -LiteralPath $StagePkgDir -Recurse -Force -ErrorAction SilentlyContinue
    }
    throw $InstallErr
}
