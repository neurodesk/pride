<#
.SYNOPSIS
Verify and atomically install (or upgrade with rollback) an offline Neurodesk PRIDE bundle onto a
Philips PRIDE host directory (default: `E:\Research\PRIDE`).

.DESCRIPTION
1. Runs `verify-bundle.ps1` against the extracted `-Bundle` directory (confirming `BUNDLE-MANIFEST.txt`
   SHA-256 integrity, required license/notice files, and no symbolic links/junctions).
2. Acquires an exclusive lifecycle lock under `-PrideRoot` (`\.pride-lifecycle.lock`) and rejects
   symbolic links or junctions on `-PrideRoot`, the source bundle tree, `<PrideRoot>\<install_dir>`,
   and `<PrideRoot>\packageconfiguration`.
3. Stages the new `<install_dir>` and `<App>.xml` inside private sibling paths under `-PrideRoot`,
   and runs `pride-runner.exe check-xml` and `pride-runner.exe self-check` on the staged package
   BEFORE exposing anything at the live target paths.
4. Cuts over `<install_dir>` and atomically replaces `<App>.xml` (`[IO.File]::Replace` on Windows),
   automatically rolling back to the previous `<install_dir>` and XML on any error.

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

$RunningOnLinux = [bool](Get-Variable -Name IsLinux -ValueOnly -ErrorAction SilentlyContinue)
if ($RunningOnLinux -and -not ('PrideInstallNativeRename' -as [type])) {
    Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;

public static class PrideInstallNativeRename
{
    private const int AT_FDCWD = -100;
    private const uint RENAME_NOREPLACE = 1;

    [DllImport("libc", EntryPoint = "renameat2", SetLastError = true)]
    private static extern int RenameAt2(int oldDirFd, string oldPath, int newDirFd, string newPath, uint flags);

    public static void MoveNoReplace(string source, string destination)
    {
        if (RenameAt2(AT_FDCWD, source, AT_FDCWD, destination, RENAME_NOREPLACE) != 0)
        {
            int err = Marshal.GetLastWin32Error();
            throw new System.IO.IOException(
                string.Format("Atomic rename '{0}' -> '{1}' failed: {2}", source, destination, new Win32Exception(err).Message),
                err);
        }
    }
}
'@
}

function Move-PathNoReplace([string]$Source, [string]$Destination) {
    if ($RunningOnLinux) {
        [PrideInstallNativeRename]::MoveNoReplace($Source, $Destination)
    }
    elseif (Test-Path -LiteralPath $Source -PathType Container) {
        [IO.Directory]::Move($Source, $Destination)
    }
    else {
        [IO.File]::Move($Source, $Destination)
    }
}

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

function Assert-TreeNoReparsePoints([string]$RootDir, [string]$Label) {
    if (-not (Test-Path -LiteralPath $RootDir)) { return }
    $RootItem = Get-Item -LiteralPath $RootDir -Force
    if (($RootItem.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
        throw "Refusing symbolic link or junction at $Label root: $RootDir"
    }
    foreach ($Item in @(Get-ChildItem -LiteralPath $RootDir -Recurse -Force)) {
        if (($Item.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
            throw "Refusing symbolic link or junction inside ${Label}: $($Item.FullName)"
        }
    }
}

function Remove-TreeNoReparse([string]$RootDir, [string]$Label) {
    if (-not (Test-Path -LiteralPath $RootDir)) { return }
    Assert-TreeNoReparsePoints $RootDir $Label
    Remove-Item -LiteralPath $RootDir -Recurse -Force
}

[void][IO.Directory]::CreateDirectory($PrideRootFull)
$TargetCfgDir = Join-Path $PrideRootFull 'packageconfiguration'
[void][IO.Directory]::CreateDirectory($TargetCfgDir)

$LifecycleLockPath = Join-Path $PrideRootFull '.pride-lifecycle.lock'
Assert-NoReparsePointInPath $LifecycleLockPath 'lifecycle lock'
$LifecycleLock = $null
try {
    $LifecycleLock = [IO.File]::Open(
        $LifecycleLockPath,
        [IO.FileMode]::OpenOrCreate,
        [IO.FileAccess]::ReadWrite,
        [IO.FileShare]::None
    )
}
catch {
    throw "Cannot acquire exclusive lifecycle lock on $LifecycleLockPath (an active PRIDE job or another install/uninstall is running): $($_.Exception.Message)"
}

$TargetPkgDir = Join-Path $PrideRootFull $InstallDirName
$TargetXmlPath = Join-Path $TargetCfgDir $SrcXml.Name
$Nonce = [Guid]::NewGuid().ToString('N')
$StagePkgDir = Join-Path $PrideRootFull (".install-stage-$InstallDirName-$Nonce")
$BackupPkgDir = Join-Path $PrideRootFull (".install-backup-$InstallDirName-$Nonce")
$StageXmlPath = Join-Path $TargetCfgDir (".install-stage-$($SrcXml.Name)-$Nonce")
$BackupXmlPath = Join-Path $TargetCfgDir (".install-backup-$($SrcXml.Name)-$Nonce")

$HadPrevPkg = $false
$HadPrevXml = $false
$SwappedPkg = $false
$SwappedXml = $false

try {
    try {
        Assert-NoReparsePointInPath $TargetPkgDir 'target package directory'
        Assert-NoReparsePointInPath $TargetCfgDir 'target packageconfiguration directory'
        Assert-NoReparsePointInPath $TargetXmlPath 'target XML file'

        # Scan the source tree BEFORE copying so Copy-Item -Recurse can never follow a symlink/junction.
        Assert-TreeNoReparsePoints $SrcPkgDir.FullName 'source bundle package'
        Assert-NoReparsePointInPath $SrcXml.FullName 'source bundle XML'

        Copy-Item -LiteralPath $SrcPkgDir.FullName -Destination $StagePkgDir -Recurse
        Assert-TreeNoReparsePoints $StagePkgDir 'staged package'
        Copy-Item -LiteralPath $SrcXml.FullName -Destination $StageXmlPath

        # Validate XML sync and self-check on the private staged copy BEFORE exposing live paths.
        $StagedRunner = Join-Path $StagePkgDir 'pride-runner.exe'
        $StagedManifest = Join-Path $StagePkgDir 'app.toml'
        & $StagedRunner check-xml --manifest $StagedManifest --xml $StageXmlPath
        if ($LASTEXITCODE -ne 0) {
            throw "Staged PRIDE XML '$StageXmlPath' is out of sync with $StagedManifest (exit $LASTEXITCODE)"
        }

        $SelfCheckArgs = @('self-check', '--manifest', $StagedManifest)
        if ($SkipRamCheck) {
            $SelfCheckArgs += '--skip-ram-check'
        }
        & $StagedRunner @SelfCheckArgs
        if ($LASTEXITCODE -ne 0) {
            throw "Staged package self-check failed with exit code $LASTEXITCODE"
        }

        if (Test-Path -LiteralPath $TargetPkgDir) {
            Assert-NoReparsePointInPath $TargetPkgDir 'existing target package directory'
            $HadPrevPkg = $true
            Move-PathNoReplace $TargetPkgDir $BackupPkgDir
        }
        Move-PathNoReplace $StagePkgDir $TargetPkgDir
        $SwappedPkg = $true

        if (Test-Path -LiteralPath $TargetXmlPath) {
            Assert-NoReparsePointInPath $TargetXmlPath 'existing target XML file'
            $HadPrevXml = $true
            if ($RunningOnLinux) {
                [IO.File]::Copy($TargetXmlPath, $BackupXmlPath, $false)
                [IO.File]::Move($StageXmlPath, $TargetXmlPath, $true)
            }
            else {
                [IO.File]::Replace($StageXmlPath, $TargetXmlPath, $BackupXmlPath)
            }
            $SwappedXml = $true
        }
        else {
            Move-PathNoReplace $StageXmlPath $TargetXmlPath
            $SwappedXml = $true
        }
    }
    catch {
        $InstallErr = $_
        Write-Warning "Installation failed ($($InstallErr.Exception.Message)); rolling back..."
        if ($SwappedXml -or $HadPrevXml) {
            if ($HadPrevXml -and (Test-Path -LiteralPath $BackupXmlPath)) {
                try {
                    if (Test-Path -LiteralPath $TargetXmlPath) {
                        if ($RunningOnLinux) {
                            [IO.File]::Move($BackupXmlPath, $TargetXmlPath, $true)
                        }
                        else {
                            [IO.File]::Replace($BackupXmlPath, $TargetXmlPath, $null)
                        }
                    }
                    else {
                        Move-PathNoReplace $BackupXmlPath $TargetXmlPath
                    }
                }
                catch { Write-Warning "XML rollback failed; backup preserved at $BackupXmlPath" }
            }
            elseif ($SwappedXml -and (Test-Path -LiteralPath $TargetXmlPath)) {
                Remove-Item -LiteralPath $TargetXmlPath -Force -ErrorAction SilentlyContinue
            }
        }
        if ($SwappedPkg -or $HadPrevPkg) {
            if ($SwappedPkg -and (Test-Path -LiteralPath $TargetPkgDir)) {
                try { Remove-TreeNoReparse $TargetPkgDir 'rolled-back target package' } catch { Write-Warning "Could not remove failed target package $TargetPkgDir" }
            }
            if ($HadPrevPkg -and (Test-Path -LiteralPath $BackupPkgDir) -and -not (Test-Path -LiteralPath $TargetPkgDir)) {
                try { Move-PathNoReplace $BackupPkgDir $TargetPkgDir } catch { Write-Warning "Package rollback failed; backup preserved at $BackupPkgDir" }
            }
        }
        if (Test-Path -LiteralPath $StageXmlPath) {
            Remove-Item -LiteralPath $StageXmlPath -Force -ErrorAction SilentlyContinue
        }
        if (Test-Path -LiteralPath $StagePkgDir) {
            try { Remove-TreeNoReparse $StagePkgDir 'staged package' } catch { }
        }
        throw $InstallErr
    }

    # Installation is committed and verified; clean up superseded backup paths best-effort.
    if ($HadPrevPkg -and (Test-Path -LiteralPath $BackupPkgDir)) {
        try { Remove-TreeNoReparse $BackupPkgDir 'backup package' } catch { Write-Warning "Installed successfully, but could not remove backup directory $BackupPkgDir : $($_.Exception.Message)" }
    }
    if ($HadPrevXml -and (Test-Path -LiteralPath $BackupXmlPath)) {
        try { Remove-Item -LiteralPath $BackupXmlPath -Force } catch { Write-Warning "Installed successfully, but could not remove backup XML $BackupXmlPath : $($_.Exception.Message)" }
    }

    Write-Host "Installed $InstallDirName cleanly into $TargetPkgDir and registered $TargetXmlPath (XML sync & self-check passed)."
}
finally {
    if ($null -ne $LifecycleLock) {
        $LifecycleLock.Dispose()
    }
}
