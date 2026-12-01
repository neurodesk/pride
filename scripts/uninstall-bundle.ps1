<#
.SYNOPSIS
Safely uninstall an installed Neurodesk PRIDE package (`<install_dir>` and its registered
`packageconfiguration\<App>.xml`) with symlink refusal, active-job lock protection, and rollback.

.DESCRIPTION
1. Acquires an exclusive lifecycle lock under `-PrideRoot` (`\.pride-lifecycle.lock`) and scans
   `<PrideRoot>\*\app.toml` (refusing reparse points/symlinks) to locate the unique installed
   package matching `-App <id>`.
2. Refuses to uninstall if `work_dir_name` or `-InputRoot` (default on Windows:
   `G:\Pride\PrideInternalInputseries`) cannot be verified, or if any active job workspace holds
   `<InputRoot>\<guid>\<work_dir_name>\.pride-job-active`, unless `-Force` is passed.
3. Atomically moves `<PrideRoot>\<install_dir>` to a private backup path (blocking new launches
   and failing on Windows if any binary/DLL is open), re-checks `.pride-job-active` before
   detaching `packageconfiguration\<App>.xml`, rolls back on any failure, and removes the backup
   tree only after verifying it contains no reparse points.

.EXAMPLE
.\scripts\uninstall-bundle.ps1 -App probe -PrideRoot E:\Research\PRIDE
#>
param(
    [Parameter(Mandatory = $true)]
    [ValidatePattern('^[a-z0-9-]+$')]
    [string]$App,
    [string]$PrideRoot = 'E:\Research\PRIDE',
    [string]$InputRoot = '',
    [switch]$Force
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$RunningOnLinux = [bool](Get-Variable -Name IsLinux -ValueOnly -ErrorAction SilentlyContinue)
if ($RunningOnLinux -and -not ('PrideUninstallNativeRename' -as [type])) {
    Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;

public static class PrideUninstallNativeRename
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
        [PrideUninstallNativeRename]::MoveNoReplace($Source, $Destination)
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

$PrideRootFull = Resolve-PSProviderPath $PrideRoot
if (-not (Test-Path -LiteralPath $PrideRootFull -PathType Container)) {
    throw "PRIDE root directory not found: $PrideRootFull"
}
Assert-NoReparsePointInPath $PrideRootFull 'PRIDE root'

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

# Standalone, zero-execution TOML 1.0 reader for installed app.toml manifests so uninstall works
# even when pride-runner.exe is missing/corrupted and decodes TOML escapes (e.g. \u002D) identically
# to Rust.
function Skip-UninstallTomlTrivia([string]$Text, [hashtable]$C, [bool]$SkipNewlines) {
    $Len = $Text.Length
    while ($C.i -lt $Len) {
        $Ch = $Text[$C.i]
        if ($Ch -eq ' ' -or $Ch -eq "`t") { $C.i++ }
        elseif ($SkipNewlines -and ($Ch -eq "`r" -or $Ch -eq "`n")) { $C.i++ }
        elseif ($Ch -eq '#') {
            while ($C.i -lt $Len -and $Text[$C.i] -ne "`n" -and $Text[$C.i] -ne "`r") { $C.i++ }
        }
        else { break }
    }
}

function Read-UninstallTomlEscape([string]$Text, [hashtable]$C, [string]$ManifestPath) {
    if ($C.i -ge $Text.Length) { throw "Unterminated TOML escape in $ManifestPath" }
    $Esc = $Text[$C.i]
    $C.i++
    switch ([int][char]$Esc) {
        0x62 { return "`b" }  # 'b'
        0x74 { return "`t" }  # 't'
        0x6E { return "`n" }  # 'n'
        0x66 { return "`f" }  # 'f'
        0x72 { return "`r" }  # 'r'
        0x22 { return '"' }   # '"'
        0x5C { return '\' }   # '\'
        0x75 {                # 'u'
            if (($C.i + 4) -gt $Text.Length) { throw "Truncated \\u escape in $ManifestPath" }
            $Hex = $Text.Substring($C.i, 4); $C.i += 4
            return [char]::ConvertFromUtf32([Convert]::ToInt32($Hex, 16))
        }
        0x55 {                # 'U'
            if (($C.i + 8) -gt $Text.Length) { throw "Truncated \\U escape in $ManifestPath" }
            $Hex = $Text.Substring($C.i, 8); $C.i += 8
            return [char]::ConvertFromUtf32([Convert]::ToInt32($Hex, 16))
        }
        default { throw "Unsupported TOML escape '\\$Esc' in $ManifestPath" }
    }
}

function Read-UninstallTomlString([string]$Text, [hashtable]$C, [string]$ManifestPath) {
    Skip-UninstallTomlTrivia $Text $C $false
    $Len = $Text.Length
    if ($C.i -ge $Len) { throw "Unexpected EOF reading TOML string in $ManifestPath" }
    $Quote = $Text[$C.i]
    if ($Quote -ne '"' -and $Quote -ne "'") { throw "Expected TOML string at offset $($C.i) in $ManifestPath" }
    $IsMulti = (($C.i + 2) -lt $Len) -and ($Text[$C.i + 1] -eq $Quote) -and ($Text[$C.i + 2] -eq $Quote)
    $Sb = [System.Text.StringBuilder]::new()
    if ($IsMulti) {
        $C.i += 3
        if ($C.i -lt $Len -and $Text[$C.i] -eq "`r" -and ($C.i + 1) -lt $Len -and $Text[$C.i + 1] -eq "`n") { $C.i += 2 }
        elseif ($C.i -lt $Len -and $Text[$C.i] -eq "`n") { $C.i++ }
        while ($C.i -lt $Len) {
            if (($C.i + 2) -lt $Len -and $Text[$C.i] -eq $Quote -and $Text[$C.i + 1] -eq $Quote -and $Text[$C.i + 2] -eq $Quote) {
                $Run = 3
                while (($C.i + $Run) -lt $Len -and $Text[$C.i + $Run] -eq $Quote -and $Run -lt 5) { $Run++ }
                for ($k = 0; $k -lt ($Run - 3); $k++) { [void]$Sb.Append($Quote) }
                $C.i += $Run
                return $Sb.ToString()
            }
            $Ch = $Text[$C.i]
            if ($Quote -eq '"' -and $Ch -eq '\') {
                $C.i++
                if ($C.i -ge $Len) { throw "Unterminated escape in multiline string ($ManifestPath)" }
                $Esc = $Text[$C.i]
                if ($Esc -eq "`r" -or $Esc -eq "`n" -or $Esc -eq ' ' -or $Esc -eq "`t") {
                    while ($C.i -lt $Len -and ($Text[$C.i] -eq ' ' -or $Text[$C.i] -eq "`t" -or $Text[$C.i] -eq "`r" -or $Text[$C.i] -eq "`n")) { $C.i++ }
                    continue
                }
                [void]$Sb.Append((Read-UninstallTomlEscape $Text $C $ManifestPath))
                continue
            }
            [void]$Sb.Append($Ch)
            $C.i++
        }
        throw "Unterminated multiline TOML string in $ManifestPath"
    }
    $C.i++
    while ($C.i -lt $Len) {
        $Ch = $Text[$C.i]
        if ($Ch -eq "`r" -or $Ch -eq "`n") { throw "Unterminated single-line TOML string in $ManifestPath" }
        if ($Ch -eq $Quote) { $C.i++; return $Sb.ToString() }
        if ($Quote -eq '"' -and $Ch -eq '\') {
            $C.i++
            [void]$Sb.Append((Read-UninstallTomlEscape $Text $C $ManifestPath))
            continue
        }
        [void]$Sb.Append($Ch)
        $C.i++
    }
    throw "Unterminated TOML string in $ManifestPath"
}

function Read-UninstallTomlKeySegments([string]$Text, [hashtable]$C, [string]$ManifestPath) {
    $Parts = [System.Collections.Generic.List[string]]::new()
    while ($true) {
        Skip-UninstallTomlTrivia $Text $C $false
        if ($C.i -ge $Text.Length) { throw "Unexpected EOF reading TOML key in $ManifestPath" }
        $Ch = $Text[$C.i]
        if ($Ch -eq '"' -or $Ch -eq "'") {
            [void]$Parts.Add((Read-UninstallTomlString $Text $C $ManifestPath))
        }
        else {
            $Start = $C.i
            while ($C.i -lt $Text.Length -and $Text[$C.i] -match '[A-Za-z0-9_-]') { $C.i++ }
            if ($C.i -eq $Start) { throw "Expected TOML key at offset $($C.i) in $ManifestPath" }
            [void]$Parts.Add($Text.Substring($Start, $C.i - $Start))
        }
        Skip-UninstallTomlTrivia $Text $C $false
        if ($C.i -lt $Text.Length -and $Text[$C.i] -eq '.') { $C.i++ } else { break }
    }
    return ,$Parts
}

function Skip-UninstallTomlValue([string]$Text, [hashtable]$C, [string]$ManifestPath) {
    Skip-UninstallTomlTrivia $Text $C $false
    if ($C.i -ge $Text.Length) { throw "Expected TOML value before EOF in $ManifestPath" }
    $Ch = $Text[$C.i]
    if ($Ch -eq '"' -or $Ch -eq "'") { [void](Read-UninstallTomlString $Text $C $ManifestPath); return }
    if ($Ch -eq '[') {
        $C.i++
        while ($true) {
            Skip-UninstallTomlTrivia $Text $C $true
            if ($C.i -ge $Text.Length) { throw "Unterminated TOML array in $ManifestPath" }
            if ($Text[$C.i] -eq ']') { $C.i++; return }
            Skip-UninstallTomlValue $Text $C $ManifestPath
            Skip-UninstallTomlTrivia $Text $C $true
            if ($C.i -lt $Text.Length -and $Text[$C.i] -eq ',') { $C.i++; continue }
            if ($C.i -lt $Text.Length -and $Text[$C.i] -eq ']') { $C.i++; return }
            throw "Expected ',' or ']' in TOML array in $ManifestPath"
        }
    }
    if ($Ch -eq '{') {
        $C.i++
        while ($true) {
            Skip-UninstallTomlTrivia $Text $C $false
            if ($C.i -ge $Text.Length) { throw "Unterminated TOML inline table in $ManifestPath" }
            if ($Text[$C.i] -eq '}') { $C.i++; return }
            [void](Read-UninstallTomlKeySegments $Text $C $ManifestPath)
            Skip-UninstallTomlTrivia $Text $C $false
            if ($C.i -ge $Text.Length -or $Text[$C.i] -ne '=') { throw "Expected '=' in inline table in $ManifestPath" }
            $C.i++
            Skip-UninstallTomlValue $Text $C $ManifestPath
            Skip-UninstallTomlTrivia $Text $C $false
            if ($C.i -lt $Text.Length -and $Text[$C.i] -eq ',') { $C.i++; continue }
            if ($C.i -lt $Text.Length -and $Text[$C.i] -eq '}') { $C.i++; return }
            throw "Expected ',' or '}' in inline table in $ManifestPath"
        }
    }
    $Start = $C.i
    while ($C.i -lt $Text.Length) {
        $Cur = $Text[$C.i]
        if ($Cur -eq "`r" -or $Cur -eq "`n" -or $Cur -eq '#' -or $Cur -eq ',' -or $Cur -eq ']' -or $Cur -eq '}') { break }
        $C.i++
    }
    if ($C.i -eq $Start) { throw "Empty TOML value in $ManifestPath" }
}

function Test-OrdEq([string]$A, [string]$B) {
    return [String]::Equals($A, $B, [StringComparison]::Ordinal)
}

function Read-InstalledManifestIdentity([string]$ManifestPath) {
    $Text = [IO.File]::ReadAllText($ManifestPath, [System.Text.UTF8Encoding]::new($false))
    if ($Text.Length -gt 0 -and [int]$Text[0] -eq 0xFEFF) { $Text = $Text.Substring(1) }
    $C = @{ i = 0 }
    $Result = @{ id = $null; work_dir_name = $null }
    $CurrentSegs = [System.Collections.Generic.List[string]]::new()

    while ($true) {
        Skip-UninstallTomlTrivia $Text $C $true
        if ($C.i -ge $Text.Length) { break }
        if ($Text[$C.i] -eq '[') {
            $IsArr = (($C.i + 1) -lt $Text.Length -and $Text[$C.i + 1] -eq '[')
            $C.i += if ($IsArr) { 2 } else { 1 }
            $Segs = Read-UninstallTomlKeySegments $Text $C $ManifestPath
            Skip-UninstallTomlTrivia $Text $C $false
            if ($IsArr) {
                if (($C.i + 1) -ge $Text.Length -or $Text[$C.i] -ne ']' -or $Text[$C.i + 1] -ne ']') { throw "Expected ']]' in $ManifestPath" }
                $C.i += 2
            }
            else {
                if ($C.i -ge $Text.Length -or $Text[$C.i] -ne ']') { throw "Expected ']' in $ManifestPath" }
                $C.i++
            }
            if ($IsArr) {
                $CurrentSegs = [System.Collections.Generic.List[string]]::new()
                [void]$CurrentSegs.Add('__array__')
            }
            else {
                $CurrentSegs = $Segs
            }
            continue
        }
        $KeySegs = Read-UninstallTomlKeySegments $Text $C $ManifestPath
        Skip-UninstallTomlTrivia $Text $C $false
        if ($C.i -ge $Text.Length -or $Text[$C.i] -ne '=') { throw "Expected '=' in $ManifestPath" }
        $C.i++

        $InRoot = ($CurrentSegs.Count -eq 0)
        $InPride = ($CurrentSegs.Count -eq 1 -and (Test-OrdEq $CurrentSegs[0] 'pride'))
        if ($InRoot -and $KeySegs.Count -eq 1 -and (Test-OrdEq $KeySegs[0] 'id')) {
            $Result.id = Read-UninstallTomlString $Text $C $ManifestPath
        }
        elseif (($InPride -and $KeySegs.Count -eq 1 -and (Test-OrdEq $KeySegs[0] 'work_dir_name')) `
            -or ($InRoot -and $KeySegs.Count -eq 2 -and (Test-OrdEq $KeySegs[0] 'pride') -and (Test-OrdEq $KeySegs[1] 'work_dir_name'))) {
            $Result.work_dir_name = Read-UninstallTomlString $Text $C $ManifestPath
        }
        elseif ($InRoot -and $KeySegs.Count -eq 1 -and (Test-OrdEq $KeySegs[0] 'pride')) {
            Skip-UninstallTomlTrivia $Text $C $false
            if ($C.i -lt $Text.Length -and $Text[$C.i] -eq '{') {
                $C.i++
                while ($true) {
                    Skip-UninstallTomlTrivia $Text $C $false
                    if ($C.i -ge $Text.Length) { throw "Unterminated [pride] inline table in $ManifestPath" }
                    if ($Text[$C.i] -eq '}') { $C.i++; break }
                    $InKey = Read-UninstallTomlKeySegments $Text $C $ManifestPath
                    Skip-UninstallTomlTrivia $Text $C $false
                    if ($C.i -ge $Text.Length -or $Text[$C.i] -ne '=') { throw "Expected '=' in inline table in $ManifestPath" }
                    $C.i++
                    if ($InKey.Count -eq 1 -and (Test-OrdEq $InKey[0] 'work_dir_name')) {
                        $Result.work_dir_name = Read-UninstallTomlString $Text $C $ManifestPath
                    }
                    else {
                        Skip-UninstallTomlValue $Text $C $ManifestPath
                    }
                    Skip-UninstallTomlTrivia $Text $C $false
                    if ($C.i -lt $Text.Length -and $Text[$C.i] -eq ',') { $C.i++; continue }
                    if ($C.i -lt $Text.Length -and $Text[$C.i] -eq '}') { $C.i++; break }
                    throw "Expected ',' or '}' in inline table in $ManifestPath"
                }
            }
            else {
                Skip-UninstallTomlValue $Text $C $ManifestPath
            }
        }
        else {
            Skip-UninstallTomlValue $Text $C $ManifestPath
        }
    }
    return $Result
}

try {
    # Discover the installed package matching -App using our standalone zero-execution TOML 1.0
    # parser so uninstall works even if pride-runner.exe is missing/corrupted and decodes TOML
    # escapes (such as \u002D in work_dir_name) identically to the runner.
    $MatchedPackages = @()
    foreach ($SubDir in @(Get-ChildItem -LiteralPath $PrideRootFull -Directory -Force)) {
        if (($SubDir.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) { continue }
        if ([String]::Equals($SubDir.Name, 'packageconfiguration', [StringComparison]::OrdinalIgnoreCase)) { continue }
        if ($SubDir.Name.StartsWith('.', [StringComparison]::Ordinal)) { continue }
        $ManifestCandidate = Join-Path $SubDir.FullName 'app.toml'
        if (-not (Test-Path -LiteralPath $ManifestCandidate -PathType Leaf)) { continue }
        $ManifestItem = Get-Item -LiteralPath $ManifestCandidate -Force
        if (($ManifestItem.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) { continue }
        try {
            $Identity = Read-InstalledManifestIdentity $ManifestCandidate
        }
        catch {
            continue
        }
        if ($null -ne $Identity.id -and (Test-OrdEq $Identity.id $App)) {
            $MatchedPackages += [pscustomobject]@{
                Dir          = $SubDir
                ManifestPath = $ManifestCandidate
                WorkDirName  = [string]$Identity.work_dir_name
            }
        }
    }

    if ($MatchedPackages.Count -eq 0) {
        throw "No installed package with id='$App' found under $PrideRootFull"
    }
    if ($MatchedPackages.Count -gt 1) {
        $DirNames = @($MatchedPackages | ForEach-Object { $_.Dir.Name })
        throw "Multiple installed directories matched id='$App' under ${PrideRootFull}: $($DirNames -join ', ')"
    }

    $TargetPkgDir = $MatchedPackages[0].Dir.FullName
    $InstallDirName = $MatchedPackages[0].Dir.Name
    $ManifestPath = $MatchedPackages[0].ManifestPath
    $WorkDirName = $MatchedPackages[0].WorkDirName
    Assert-NoReparsePointInPath $TargetPkgDir 'installed package directory'
    Assert-NoReparsePointInPath $ManifestPath 'installed app.toml'

    # Resolve the PRIDE input root and fail closed unless -Force is passed if active-job status
    # cannot be verified or any <guid>\<work_dir_name>\.pride-job-active marker is present.
    $EffectiveInputRoot = if (-not [string]::IsNullOrWhiteSpace($InputRoot)) {
        Resolve-PSProviderPath $InputRoot
    } elseif (-not $RunningOnLinux) {
        'G:\Pride\PrideInternalInputseries'
    } else {
        ''
    }

    function Assert-NoActiveJobs {
        if ($Force) { return }
        if ([string]::IsNullOrWhiteSpace($WorkDirName)) {
            throw "Could not parse [pride].work_dir_name from $ManifestPath to verify active jobs (pass -Force to override)"
        }
        if ([string]::IsNullOrWhiteSpace($EffectiveInputRoot) -or -not (Test-Path -LiteralPath $EffectiveInputRoot -PathType Container)) {
            throw "PRIDE input root '$EffectiveInputRoot' not found; cannot verify active jobs for '$App' (pass -InputRoot <dir> or -Force to override)"
        }
        Assert-NoReparsePointInPath $EffectiveInputRoot 'PRIDE input root'
        foreach ($GuidDir in @(Get-ChildItem -LiteralPath $EffectiveInputRoot -Directory -Force)) {
            if (($GuidDir.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) { continue }
            $WorkDirPath = Join-Path $GuidDir.FullName $WorkDirName
            if (-not (Test-Path -LiteralPath $WorkDirPath)) { continue }
            $ActiveMarker = Join-Path $WorkDirPath '.pride-job-active'
            if (Test-Path -LiteralPath $ActiveMarker) {
                $MarkerDetail = ''
                try { $MarkerDetail = (Get-Content -LiteralPath $ActiveMarker -Raw -ErrorAction SilentlyContinue).Trim() } catch { }
                $DetailSuffix = if (-not [string]::IsNullOrWhiteSpace($MarkerDetail)) { " [$MarkerDetail]" } else { '' }
                throw "Refusing to uninstall '$App' while active job marker exists at $ActiveMarker$DetailSuffix (verify the PID is not running and remove the stale marker or pass -Force to override)"
            }
        }
    }

    Assert-NoActiveJobs

    # Locate the matching PRIDE XML file under packageconfiguration\ referencing $InstallDirName\pride-launch.pl.
    $TargetCfgDir = Join-Path $PrideRootFull 'packageconfiguration'
    $TargetXmlPath = $null
    if (Test-Path -LiteralPath $TargetCfgDir -PathType Container) {
        Assert-NoReparsePointInPath $TargetCfgDir 'packageconfiguration directory'
        $MatchedXmls = @()
        $InstallToken = "\$InstallDirName\pride-launch.pl"
        foreach ($XmlFile in @(Get-ChildItem -LiteralPath $TargetCfgDir -File -Filter '*.xml')) {
            if (($XmlFile.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) { continue }
            $XmlText = [IO.File]::ReadAllText($XmlFile.FullName, [Text.Encoding]::UTF8)
            if ($XmlText.IndexOf($InstallToken, [StringComparison]::OrdinalIgnoreCase) -ge 0) {
                $MatchedXmls += $XmlFile
            }
        }
        if ($MatchedXmls.Count -gt 1) {
            throw "Multiple PRIDE XML files reference '$InstallDirName': $($MatchedXmls.Name -join ', ')"
        }
        if ($MatchedXmls.Count -eq 1) {
            $TargetXmlPath = $MatchedXmls[0].FullName
            Assert-NoReparsePointInPath $TargetXmlPath 'registered PRIDE XML'
        }
    }

    $Nonce = [Guid]::NewGuid().ToString('N')
    $BackupPkgDir = Join-Path $PrideRootFull (".uninstall-backup-$InstallDirName-$Nonce")
    $BackupXmlPath = if ($TargetXmlPath) {
        Join-Path $TargetCfgDir (".uninstall-backup-$(Split-Path -Leaf $TargetXmlPath)-$Nonce")
    } else { $null }

    $MovedPkg = $false
    $MovedXml = $false
    try {
        # Move the package directory first: blocks new PRIDE launches and fails immediately on
        # Windows if any binary/DLL inside the package is open, before the XML is touched.
        Move-PathNoReplace $TargetPkgDir $BackupPkgDir
        $MovedPkg = $true

        # Re-check active jobs after detaching the package directory so a job that started in the
        # narrow window before Move-PathNoReplace forces an immediate rollback.
        Assert-NoActiveJobs

        if ($TargetXmlPath) {
            Move-PathNoReplace $TargetXmlPath $BackupXmlPath
            $MovedXml = $true
        }
    }
    catch {
        $UninstallErr = $_
        Write-Warning "Uninstall failed ($($UninstallErr.Exception.Message)); rolling back..."
        if ($MovedXml -and (Test-Path -LiteralPath $BackupXmlPath) -and -not (Test-Path -LiteralPath $TargetXmlPath)) {
            try { Move-PathNoReplace $BackupXmlPath $TargetXmlPath } catch { Write-Warning "XML rollback failed; preserved at $BackupXmlPath" }
        }
        if ($MovedPkg -and (Test-Path -LiteralPath $BackupPkgDir) -and -not (Test-Path -LiteralPath $TargetPkgDir)) {
            try { Move-PathNoReplace $BackupPkgDir $TargetPkgDir } catch { Write-Warning "Package rollback failed; preserved at $BackupPkgDir" }
        }
        throw $UninstallErr
    }

    # Both target paths are atomically detached; delete backups best-effort after reparse scan.
    if ($MovedPkg -and (Test-Path -LiteralPath $BackupPkgDir)) {
        try { Remove-TreeNoReparse $BackupPkgDir 'uninstalled backup package' } catch { Write-Warning "Uninstalled $App, but could not remove backup directory $BackupPkgDir : $($_.Exception.Message)" }
    }
    if ($MovedXml -and (Test-Path -LiteralPath $BackupXmlPath)) {
        try { Remove-Item -LiteralPath $BackupXmlPath -Force } catch { Write-Warning "Uninstalled $App, but could not remove backup XML $BackupXmlPath : $($_.Exception.Message)" }
    }

    Write-Host "Uninstalled $App ($InstallDirName) cleanly from $PrideRootFull."
}
finally {
    if ($null -ne $LifecycleLock) {
        $LifecycleLock.Dispose()
    }
}
