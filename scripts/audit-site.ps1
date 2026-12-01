<#
.SYNOPSIS
Audit an entire Philips PRIDE site installation (`E:\Research\PRIDE`) in one command.

.DESCRIPTION
Non-destructive site health check for Philips PRIDE consoles and workstations (never modifies
installed packages, PRIDE XML registrations, or job workspaces):
1. Coordinates with `<PrideRoot>\.pride-lifecycle.lock` (initializing the lock file if absent and
   holding a shared read handle `FileMode.Open` / `FileAccess.Read` / `FileShare.Read` across the
   entire scan, integrity verification, and `pride-runner.exe` calls so concurrent PRIDE jobs
   continue while any install/uninstall is serialized and detected cleanly).
2. Discovers all installed Neurodesk PRIDE package directories under `-PrideRoot` (`*\app.toml`),
   refusing symbolic links or junctions anywhere in `-PrideRoot`, `packageconfiguration\`, or any
   installed package tree (using a junction-safe manual directory walk), and flags leftover
   `.install-*` / `.uninstall-*` staging/backup paths.
3. Verifies each installed package's `PACKAGE-MANIFEST.txt` (SHA-256 full-tree integrity, detecting
   missing, modified, unreadable, or unexpected files) BEFORE executing `pride-runner.exe`.
4. For integrity-verified packages, runs `pride-runner.exe validate-manifest --json`, locates the
   registered `packageconfiguration\<App>.xml` referencing `\<install_dir>\pride-launch.pl`, runs
   `pride-runner.exe check-xml`, and runs `pride-runner.exe self-check`.
5. Detects duplicate app IDs across folders and orphaned Neurodesk `*.xml` files in
   `packageconfiguration\` (referencing `\pride-launch.pl`), while reporting unrelated third-party
   PRIDE XML files separately in the non-fatal `foreign_xmls` array.
6. When `-InputRoot` is available (default on Windows: `G:\Pride\PrideInternalInputseries`; failed
   closed if explicitly supplied and blank/invalid/missing/symlinked), counts active
   `.pride-job-active` workspaces and completed (GC-reclaimable) work directories/bytes per app
   without reading or emitting any patient/DICOM metadata.
7. If `-JsonOut` is supplied, requires the resolved canonical filesystem destination to lie outside
   `-PrideRoot` and `-InputRoot` (including across Windows `subst` drives and 8.3 short names) and
   creates it exclusively (`FileMode.CreateNew`) so existing files can never be overwritten.

Exits 0 only when at least one package is installed and every check passes; exits 1 otherwise
(always emitting the report first once argument validation succeeds).

.EXAMPLE
.\scripts\audit-site.ps1 -PrideRoot E:\Research\PRIDE
.EXAMPLE
.\scripts\audit-site.ps1 -PrideRoot E:\Research\PRIDE -JsonOut C:\temp\site-audit.json
#>
param(
    [string]$PrideRoot = 'E:\Research\PRIDE',
    [string]$InputRoot = '',
    [switch]$SkipRamCheck,
    [string]$JsonOut = '',
    [switch]$Json
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$RunningOnLinux = [bool](Get-Variable -Name IsLinux -ValueOnly -ErrorAction SilentlyContinue)
$PathComparison = if ($RunningOnLinux) { [StringComparison]::Ordinal } else { [StringComparison]::OrdinalIgnoreCase }

if (-not $RunningOnLinux -and -not ('PrideAuditNativePath' -as [type])) {
    Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Text;

public static class PrideAuditNativePath
{
    private const uint FILE_SHARE_READ = 0x00000001;
    private const uint FILE_SHARE_WRITE = 0x00000002;
    private const uint FILE_SHARE_DELETE = 0x00000004;
    private const uint OPEN_EXISTING = 3;
    private const uint FILE_FLAG_BACKUP_SEMANTICS = 0x02000000;
    private const uint VOLUME_NAME_NT = 0x2;
    private static readonly IntPtr INVALID_HANDLE_VALUE = new IntPtr(-1);

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern IntPtr CreateFileW(
        string lpFileName,
        uint dwDesiredAccess,
        uint dwShareMode,
        IntPtr lpSecurityAttributes,
        uint dwCreationDisposition,
        uint dwFlagsAndAttributes,
        IntPtr hTemplateFile);

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern uint GetFinalPathNameByHandleW(
        IntPtr hFile,
        StringBuilder lpszFilePath,
        uint cchFilePath,
        uint dwFlags);

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool CloseHandle(IntPtr hObject);

    public static string GetFinalNtPath(string existingPath)
    {
        IntPtr handle = CreateFileW(
            existingPath,
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            IntPtr.Zero,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            IntPtr.Zero);
        if (handle == INVALID_HANDLE_VALUE)
        {
            int err = Marshal.GetLastWin32Error();
            throw new System.IO.IOException(
                string.Format("CreateFileW failed for '{0}': {1}", existingPath, new Win32Exception(err).Message),
                err);
        }
        try
        {
            uint required = GetFinalPathNameByHandleW(handle, null, 0, VOLUME_NAME_NT);
            if (required == 0)
            {
                int err = Marshal.GetLastWin32Error();
                throw new System.IO.IOException(
                    string.Format("GetFinalPathNameByHandleW failed for '{0}': {1}", existingPath, new Win32Exception(err).Message),
                    err);
            }
            var sb = new StringBuilder((int)required + 1);
            uint written = GetFinalPathNameByHandleW(handle, sb, (uint)sb.Capacity, VOLUME_NAME_NT);
            if (written == 0 || written >= sb.Capacity)
            {
                int err = Marshal.GetLastWin32Error();
                throw new System.IO.IOException(
                    string.Format("GetFinalPathNameByHandleW failed for '{0}': {1}", existingPath, new Win32Exception(err).Message),
                    err);
            }
            return sb.ToString();
        }
        finally
        {
            CloseHandle(handle);
        }
    }
}
'@
}

function Resolve-PSProviderPath([string]$RawPath) {
    if ([string]::IsNullOrWhiteSpace($RawPath)) {
        throw 'Path argument must not be empty'
    }
    $Unresolved = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($RawPath)
    return [IO.Path]::GetFullPath($Unresolved)
}

function Resolve-CanonicalFilesystemPath([string]$FullPath) {
    if ($RunningOnLinux) {
        return $FullPath
    }
    # Walk up to the deepest existing ancestor and resolve its canonical NT device path
    # (resolving Windows subst drives, 8.3 short names, and \\?\ prefixes), then re-append tail.
    $Root = [IO.Path]::GetPathRoot($FullPath)
    $Current = if ($FullPath.Length -gt $Root.Length) { $FullPath.TrimEnd('\', '/') } else { $FullPath }
    if ($Current -match '^[A-Za-z]:$') { $Current = $Current + '\' }
    $Tail = New-Object 'System.Collections.Generic.List[string]'
    while (-not [string]::IsNullOrEmpty($Current)) {
        $Probe = Get-Item -LiteralPath $Current -Force -ErrorAction SilentlyContinue
        if ($null -ne $Probe) {
            $FinalBase = [PrideAuditNativePath]::GetFinalNtPath($Current).TrimEnd('\', '/')
            for ($i = $Tail.Count - 1; $i -ge 0; $i--) {
                $FinalBase = $FinalBase + '\' + $Tail[$i]
            }
            return $FinalBase
        }
        if ([String]::Equals($Current, $Root, [StringComparison]::OrdinalIgnoreCase)) { break }
        $Leaf = Split-Path -Leaf $Current
        $Parent = Split-Path -Parent $Current
        if ([string]::IsNullOrEmpty($Parent) -or $Parent -eq $Current) { break }
        $Tail.Add($Leaf)
        $Current = $Parent
    }
    if (-not [string]::IsNullOrEmpty($Root)) {
        $FinalRoot = [PrideAuditNativePath]::GetFinalNtPath($Root).TrimEnd('\', '/')
        for ($i = $Tail.Count - 1; $i -ge 0; $i--) {
            $FinalRoot = $FinalRoot + '\' + $Tail[$i]
        }
        return $FinalRoot
    }
    throw "Cannot resolve canonical filesystem path for: $FullPath"
}

function Test-PathInsideRoot([string]$CandidateFull, [string]$RootFull) {
    if ([string]::IsNullOrWhiteSpace($CandidateFull) -or [string]::IsNullOrWhiteSpace($RootFull)) {
        return $false
    }
    $Sep = [IO.Path]::DirectorySeparatorChar
    $CandTrim = $CandidateFull.TrimEnd('\', '/')
    $RootTrim = $RootFull.TrimEnd('\', '/')
    if ([string]::IsNullOrEmpty($RootTrim)) {
        # Root is filesystem root (e.g. '/').
        return $CandidateFull.StartsWith([string]$Sep, $PathComparison)
    }
    if ([String]::Equals($CandTrim, $RootTrim, $PathComparison)) {
        return $true
    }
    $RootWithSep = $RootTrim + $Sep
    return $CandidateFull.StartsWith($RootWithSep, $PathComparison)
}

function Assert-JsonOutConfinedOutside([string]$JsonOutFullPath, [string]$PrideRootFullPath, [string]$PrideRootCanonPath, [string]$InputRootFullPath, [string]$InputRootCanonPath) {
    Assert-NoReparsePointInPath $JsonOutFullPath 'JSON output'
    $JsonOutCanon = Resolve-CanonicalFilesystemPath $JsonOutFullPath
    if ((Test-PathInsideRoot $JsonOutFullPath $PrideRootFullPath) -or (Test-PathInsideRoot $JsonOutCanon $PrideRootCanonPath)) {
        throw "-JsonOut path must be outside -PrideRoot ($PrideRootFullPath): $JsonOutFullPath"
    }
    if (-not [string]::IsNullOrWhiteSpace($InputRootFullPath)) {
        if ((Test-PathInsideRoot $JsonOutFullPath $InputRootFullPath) -or (-not [string]::IsNullOrWhiteSpace($InputRootCanonPath) -and (Test-PathInsideRoot $JsonOutCanon $InputRootCanonPath))) {
            throw "-JsonOut path must be outside -InputRoot ($InputRootFullPath): $JsonOutFullPath"
        }
    }
}

function Assert-NoReparsePointInPath([string]$FullPath, [string]$Label) {
    $Current = $FullPath.TrimEnd('\', '/')
    if ([string]::IsNullOrEmpty($Current)) { return }
    $Root = [IO.Path]::GetPathRoot($FullPath)
    $RootLen = $Root.TrimEnd('\', '/').Length
    while ($Current -and $Current.Length -gt $RootLen) {
        # Use Get-Item -Force directly (not Test-Path) so dangling symlinks are detected too.
        $Item = Get-Item -LiteralPath $Current -Force -ErrorAction SilentlyContinue
        if ($null -ne $Item -and (($Item.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0)) {
            throw "Refusing symbolic link or junction in $Label path: $Current"
        }
        $Parent = Split-Path -Parent $Current
        if ([string]::IsNullOrEmpty($Parent) -or $Parent -eq $Current) { break }
        $Current = $Parent
    }
}

function Format-WindowsCommandLineArg([string]$Arg) {
    if ($null -eq $Arg -or $Arg.Length -eq 0) {
        return '""'
    }
    if ($Arg -notmatch '[\s"]') {
        return $Arg
    }
    $Sb = [System.Text.StringBuilder]::new()
    [void]$Sb.Append('"')
    $Backslashes = 0
    for ($i = 0; $i -lt $Arg.Length; $i++) {
        $Ch = $Arg[$i]
        if ($Ch -eq '\') {
            $Backslashes++
        }
        elseif ($Ch -eq '"') {
            [void]$Sb.Append(('\' * ($Backslashes * 2 + 1)))
            [void]$Sb.Append('"')
            $Backslashes = 0
        }
        else {
            if ($Backslashes -gt 0) {
                [void]$Sb.Append(('\' * $Backslashes))
                $Backslashes = 0
            }
            [void]$Sb.Append($Ch)
        }
    }
    if ($Backslashes -gt 0) {
        [void]$Sb.Append(('\' * ($Backslashes * 2)))
    }
    [void]$Sb.Append('"')
    return $Sb.ToString()
}

function Invoke-Runner([string]$ExePath, [string[]]$Arguments) {
    $Proc = $null
    try {
        $Psi = New-Object System.Diagnostics.ProcessStartInfo
        $Psi.FileName = $ExePath
        $Psi.UseShellExecute = $false
        $Psi.CreateNoWindow = $true
        $Psi.RedirectStandardOutput = $true
        $Psi.RedirectStandardError = $true
        if ($null -ne $Psi.PSObject.Properties['ArgumentList']) {
            foreach ($A in $Arguments) {
                [void]$Psi.ArgumentList.Add($A)
            }
        }
        else {
            $Psi.Arguments = (@($Arguments | ForEach-Object { Format-WindowsCommandLineArg $_ }) -join ' ')
        }

        $Proc = [System.Diagnostics.Process]::Start($Psi)
        if ($null -eq $Proc) {
            return [pscustomobject]@{
                ExitCode = -1
                StdOut   = ''
                StdErr   = "Failed to start '$ExePath' (Process.Start returned null)"
                Combined = "Failed to start '$ExePath' (Process.Start returned null)"
            }
        }
        $OutTask = $Proc.StandardOutput.ReadToEndAsync()
        $ErrTask = $Proc.StandardError.ReadToEndAsync()
        $Proc.WaitForExit()
        $StdOut = $OutTask.GetAwaiter().GetResult()
        $StdErr = $ErrTask.GetAwaiter().GetResult()
        $Combined = if ([string]::IsNullOrWhiteSpace($StdErr)) {
            $StdOut
        }
        elseif ([string]::IsNullOrWhiteSpace($StdOut)) {
            $StdErr
        }
        else {
            "$StdOut`n$StdErr"
        }
        return [pscustomobject]@{
            ExitCode = [int]$Proc.ExitCode
            StdOut   = [string]$StdOut
            StdErr   = [string]$StdErr
            Combined = [string]$Combined
        }
    }
    catch {
        $Msg = "Failed to execute '$ExePath': $($_.Exception.Message)"
        return [pscustomobject]@{
            ExitCode = -1
            StdOut   = ''
            StdErr   = $Msg
            Combined = $Msg
        }
    }
    finally {
        if ($null -ne $Proc) {
            $Proc.Dispose()
        }
    }
}

function Test-PackageManifestZeroExec([string]$PkgDirFull, [System.Collections.Generic.List[string]]$Errors) {
    try {
        $ManifestFile = Join-Path $PkgDirFull 'PACKAGE-MANIFEST.txt'
        $ManifestItem = Get-Item -LiteralPath $ManifestFile -Force -ErrorAction SilentlyContinue
        if ($null -eq $ManifestItem) {
            $Errors.Add('Missing PACKAGE-MANIFEST.txt')
            return $false
        }
        if (($ManifestItem.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
            $Errors.Add('PACKAGE-MANIFEST.txt must not be a symbolic link')
            return $false
        }
        if ($ManifestItem.PSIsContainer) {
            $Errors.Add('PACKAGE-MANIFEST.txt must be a regular file')
            return $false
        }

        # Manual BFS directory walk (PowerShell 5.1 junction-safe: never descends into reparse points).
        $PkgRootWithSep = $PkgDirFull.TrimEnd('\', '/') + [IO.Path]::DirectorySeparatorChar
        $ActualByRel = New-Object 'System.Collections.Generic.Dictionary[string,string]' ([StringComparer]::Ordinal)
        $ActualByLower = New-Object 'System.Collections.Generic.Dictionary[string,string]' ([StringComparer]::OrdinalIgnoreCase)
        $DirQueue = New-Object 'System.Collections.Generic.Queue[string]'
        $DirQueue.Enqueue($PkgDirFull)
        while ($DirQueue.Count -gt 0) {
            $CurDir = $DirQueue.Dequeue()
            foreach ($Item in @(Get-ChildItem -LiteralPath $CurDir -Force)) {
                $RelRaw = $Item.FullName.Substring($PkgRootWithSep.Length).Replace('\', '/')
                if (($Item.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
                    $Errors.Add("Symbolic link or junction refused inside package: $RelRaw")
                    return $false
                }
                if ($Item.PSIsContainer) {
                    $DirQueue.Enqueue($Item.FullName)
                    continue
                }
                if ([String]::Equals($RelRaw, 'PACKAGE-MANIFEST.txt', [StringComparison]::OrdinalIgnoreCase)) { continue }
                $ActualByRel[$RelRaw] = $Item.FullName
                $ActualByLower[$RelRaw] = $RelRaw
            }
        }

        # ReadAllLines returns an empty string[] for 0-byte files (unlike Get-Content which can yield $null).
        $Lines = [IO.File]::ReadAllLines($ManifestFile, [Text.Encoding]::UTF8)
        $InEntries = $false
        $Entries = New-Object 'System.Collections.Generic.Dictionary[string,string]' ([StringComparer]::Ordinal)
        $SeenLower = New-Object 'System.Collections.Generic.HashSet[string]' ([StringComparer]::OrdinalIgnoreCase)
        foreach ($RawLine in $Lines) {
            $Line = $RawLine.TrimEnd("`r")
            if (-not $InEntries) {
                if ($Line -eq 'SHA-256  path') {
                    $InEntries = $true
                }
                continue
            }
            if ([string]::IsNullOrWhiteSpace($Line)) { continue }
            if ($Line -notmatch '^([0-9A-Fa-f]{64})  (.+)$') {
                $Errors.Add("Malformed PACKAGE-MANIFEST.txt entry: '$Line'")
                return $false
            }
            $ExpectedHash = $Matches[1].ToUpperInvariant()
            $RelPath = $Matches[2]
            if ($RelPath.Contains('\') -or $RelPath.StartsWith('/') -or $RelPath -match '^[A-Za-z]:' `
                -or @($RelPath -split '/' | Where-Object { $_ -eq '' -or $_ -eq '.' -or $_ -eq '..' }).Count -gt 0) {
                $Errors.Add("Unsafe path in PACKAGE-MANIFEST.txt: '$RelPath'")
                return $false
            }
            if ([String]::Equals($RelPath, 'PACKAGE-MANIFEST.txt', [StringComparison]::OrdinalIgnoreCase)) {
                $Errors.Add('PACKAGE-MANIFEST.txt must not list itself')
                return $false
            }
            if (-not $SeenLower.Add($RelPath)) {
                $Errors.Add("Duplicate path in PACKAGE-MANIFEST.txt: '$RelPath'")
                return $false
            }
            $Entries[$RelPath] = $ExpectedHash
        }
        if (-not $InEntries -or $Entries.Count -eq 0) {
            $Errors.Add('PACKAGE-MANIFEST.txt contains no file entries')
            return $false
        }
        if (-not $SeenLower.Contains('pride-runner.exe')) {
            $Errors.Add('PACKAGE-MANIFEST.txt does not pin pride-runner.exe')
            return $false
        }

        $Ok = $true
        foreach ($RelPath in $Entries.Keys) {
            $DiskPath = $null
            if ($ActualByRel.ContainsKey($RelPath)) {
                $DiskPath = $ActualByRel[$RelPath]
            }
            elseif (-not $RunningOnLinux -and $ActualByLower.ContainsKey($RelPath)) {
                $DiskPath = $ActualByRel[$ActualByLower[$RelPath]]
            }
            if ($null -eq $DiskPath) {
                $Errors.Add("Missing file listed in PACKAGE-MANIFEST.txt: $RelPath")
                $Ok = $false
                continue
            }
            try {
                $ActualHash = (Get-FileHash -LiteralPath $DiskPath -Algorithm SHA256).Hash.ToUpperInvariant()
                if ($ActualHash -ne $Entries[$RelPath]) {
                    $Errors.Add("SHA-256 mismatch for $RelPath (expected $($Entries[$RelPath]), got $ActualHash)")
                    $Ok = $false
                }
            }
            catch {
                $Errors.Add("Failed to hash ${RelPath}: $($_.Exception.Message)")
                $Ok = $false
            }
        }
        foreach ($ActualRel in $ActualByRel.Keys) {
            $Listed = if ($RunningOnLinux) { $Entries.ContainsKey($ActualRel) } else { $SeenLower.Contains($ActualRel) }
            if (-not $Listed) {
                $Errors.Add("Unexpected file not listed in PACKAGE-MANIFEST.txt: $ActualRel")
                $Ok = $false
            }
        }
        return $Ok
    }
    catch {
        $Errors.Add("PACKAGE-MANIFEST.txt verification failed: $($_.Exception.Message)")
        return $false
    }
}

function Measure-DirectoryRegularBytes([string]$DirPath, [System.Collections.Generic.List[string]]$Errors) {
    # Manual BFS walk so Windows PowerShell 5.1 never traverses junctions or symlinks.
    $Total = [int64]0
    $Queue = New-Object 'System.Collections.Generic.Queue[string]'
    $Queue.Enqueue($DirPath)
    while ($Queue.Count -gt 0) {
        $Cur = $Queue.Dequeue()
        try {
            $Children = @(Get-ChildItem -LiteralPath $Cur -Force)
        }
        catch {
            $Errors.Add("Failed to enumerate workspace directory ${Cur}: $($_.Exception.Message)")
            continue
        }
        foreach ($Item in $Children) {
            if (($Item.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) { continue }
            if ($Item.PSIsContainer) {
                $Queue.Enqueue($Item.FullName)
            }
            else {
                $Total += [int64]$Item.Length
            }
        }
    }
    return $Total
}

# Validate -PrideRoot up front (reparse check runs before container check so dangling symlinks fail clearly).
$PrideRootFull = Resolve-PSProviderPath $PrideRoot
Assert-NoReparsePointInPath $PrideRootFull 'PRIDE root'
if (-not (Test-Path -LiteralPath $PrideRootFull -PathType Container)) {
    throw "PRIDE root directory not found: $PrideRootFull"
}
$PrideRootCanon = Resolve-CanonicalFilesystemPath $PrideRootFull

# Validate -InputRoot up front: use $PSBoundParameters so an explicitly blank/whitespace value
# fails closed instead of silently falling back to the default.
$InputRootExplicit = $PSBoundParameters.ContainsKey('InputRoot')
if ($InputRootExplicit -and [string]::IsNullOrWhiteSpace($InputRoot)) {
    throw '-InputRoot must not be empty or whitespace when explicitly provided'
}
$EffectiveInputRoot = if ($InputRootExplicit) {
    Resolve-PSProviderPath $InputRoot
}
elseif (-not $RunningOnLinux) {
    'G:\Pride\PrideInternalInputseries'
}
else {
    ''
}
$InputRootAvailable = $false
$InputRootCanon = ''
if ($InputRootExplicit) {
    Assert-NoReparsePointInPath $EffectiveInputRoot 'PRIDE input root'
    if (-not (Test-Path -LiteralPath $EffectiveInputRoot -PathType Container)) {
        throw "PRIDE input root directory not found or is not a directory: $EffectiveInputRoot"
    }
    $InputRootCanon = Resolve-CanonicalFilesystemPath $EffectiveInputRoot
    $InputRootAvailable = $true
}
elseif (-not [string]::IsNullOrWhiteSpace($EffectiveInputRoot)) {
    # Canonicalize the default Windows input root through its deepest existing ancestor even when
    # the leaf directory does not exist yet, so a subst/8.3 alias cannot create files inside it.
    $DefaultInputDrive = [IO.Path]::GetPathRoot($EffectiveInputRoot)
    if (-not [string]::IsNullOrEmpty($DefaultInputDrive) -and (Test-Path -LiteralPath $DefaultInputDrive)) {
        Assert-NoReparsePointInPath $EffectiveInputRoot 'PRIDE input root'
        $InputRootCanon = Resolve-CanonicalFilesystemPath $EffectiveInputRoot
    }
    $DefaultInputItem = Get-Item -LiteralPath $EffectiveInputRoot -Force -ErrorAction SilentlyContinue
    if ($null -ne $DefaultInputItem -and $DefaultInputItem.PSIsContainer) {
        $InputRootAvailable = $true
    }
}

# Validate -JsonOut up front: must be outside -PrideRoot and -InputRoot (including canonical
# Windows subst/short-name resolution), non-reparse, and not already existing.
$JsonOutExplicit = $PSBoundParameters.ContainsKey('JsonOut')
if ($JsonOutExplicit -and [string]::IsNullOrWhiteSpace($JsonOut)) {
    throw '-JsonOut must not be empty or whitespace when explicitly provided'
}
$JsonOutFull = if ($JsonOutExplicit) { Resolve-PSProviderPath $JsonOut } else { '' }
if ($JsonOutFull) {
    Assert-JsonOutConfinedOutside $JsonOutFull $PrideRootFull $PrideRootCanon $EffectiveInputRoot $InputRootCanon
    $ExistingJsonOut = Get-Item -LiteralPath $JsonOutFull -Force -ErrorAction SilentlyContinue
    if ($null -ne $ExistingJsonOut) {
        throw "Refusing to overwrite existing -JsonOut path: $JsonOutFull"
    }
}

$SiteErrors = New-Object 'System.Collections.Generic.List[string]'
$OrphanStagingDirs = New-Object 'System.Collections.Generic.List[string]'
$OrphanXmls = New-Object 'System.Collections.Generic.List[string]'
$ForeignXmls = New-Object 'System.Collections.Generic.List[string]'
$DuplicateAppIds = New-Object 'System.Collections.Generic.List[string]'
$PackageReports = New-Object 'System.Collections.Generic.List[object]'

# Always acquire and hold a shared read handle on <PrideRoot>\.pride-lifecycle.lock BEFORE scanning,
# verifying PACKAGE-MANIFEST.txt, or launching pride-runner.exe (initializing the lock file if
# absent, matching LifecycleReadGuard in pride-runner) so no concurrent install/uninstall can mutate
# a package between hash verification and execution.
$LifecycleLockPath = Join-Path $PrideRootFull '.pride-lifecycle.lock'
$LifecycleLock = $null
$LifecycleBlocked = $false

try {
    $LockItem = Get-Item -LiteralPath $LifecycleLockPath -Force -ErrorAction SilentlyContinue
    if ($null -eq $LockItem) {
        try {
            $InitLock = [IO.File]::Open(
                $LifecycleLockPath,
                [IO.FileMode]::CreateNew,
                [IO.FileAccess]::Write,
                [IO.FileShare]::None
            )
            $InitLock.Dispose()
        }
        catch {
            # If another process created the lock concurrently, proceed to inspect & open shared.
            if ($null -eq (Get-Item -LiteralPath $LifecycleLockPath -Force -ErrorAction SilentlyContinue)) {
                $SiteErrors.Add("Cannot initialize PRIDE lifecycle lock ${LifecycleLockPath}: $($_.Exception.Message)")
                $LifecycleBlocked = $true
            }
        }
        $LockItem = Get-Item -LiteralPath $LifecycleLockPath -Force -ErrorAction SilentlyContinue
    }

    if (-not $LifecycleBlocked) {
        if ($null -eq $LockItem) {
            $SiteErrors.Add("PRIDE lifecycle lock missing after initialization: $LifecycleLockPath")
            $LifecycleBlocked = $true
        }
        elseif (($LockItem.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
            $SiteErrors.Add("Refusing symbolic link or junction at lifecycle lock: $LifecycleLockPath")
            $LifecycleBlocked = $true
        }
        elseif ($LockItem.PSIsContainer) {
            $SiteErrors.Add("Lifecycle lock path is a directory, expected file: $LifecycleLockPath")
            $LifecycleBlocked = $true
        }
        else {
            try {
                $LifecycleLock = [IO.File]::Open(
                    $LifecycleLockPath,
                    [IO.FileMode]::Open,
                    [IO.FileAccess]::Read,
                    [IO.FileShare]::Read
                )
            }
            catch {
                $SiteErrors.Add("Lifecycle operation in progress: cannot acquire shared read lock on ${LifecycleLockPath}: $($_.Exception.Message)")
                $LifecycleBlocked = $true
            }
        }
    }

    if (-not $LifecycleBlocked) {
        # Inspect packageconfiguration\ XMLs first (refusing reparse points).
        $CfgDir = Join-Path $PrideRootFull 'packageconfiguration'
        $XmlEntries = @()
        $CfgItem = Get-Item -LiteralPath $CfgDir -Force -ErrorAction SilentlyContinue
        if ($null -ne $CfgItem) {
            if (($CfgItem.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
                $SiteErrors.Add("Refusing symbolic link or junction at packageconfiguration: $CfgDir")
            }
            elseif (-not $CfgItem.PSIsContainer) {
                $SiteErrors.Add("packageconfiguration is not a directory: $CfgDir")
            }
            else {
                $CfgChildren = @()
                try {
                    $CfgChildren = @(Get-ChildItem -LiteralPath $CfgDir -Force | Sort-Object Name)
                }
                catch {
                    $SiteErrors.Add("Failed to enumerate packageconfiguration directory ${CfgDir}: $($_.Exception.Message)")
                }
                foreach ($Child in $CfgChildren) {
                    if (($Child.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
                        $SiteErrors.Add("Symbolic link or junction refused inside packageconfiguration: $($Child.Name)")
                        continue
                    }
                    if ($Child.Name.StartsWith('.install-', [StringComparison]::OrdinalIgnoreCase) `
                        -or $Child.Name.StartsWith('.uninstall-', [StringComparison]::OrdinalIgnoreCase)) {
                        $OrphanStagingDirs.Add("packageconfiguration/$($Child.Name)")
                        continue
                    }
                    if (-not $Child.PSIsContainer -and $Child.Name.EndsWith('.xml', [StringComparison]::OrdinalIgnoreCase)) {
                        try {
                            # ReadAllText returns "" for 0-byte files (unlike Get-Content -Raw which returns $null).
                            $XmlContent = [IO.File]::ReadAllText($Child.FullName, [Text.Encoding]::UTF8)
                            $XmlEntries += [pscustomobject]@{
                                Name    = $Child.Name
                                Path    = $Child.FullName
                                Content = $XmlContent
                            }
                        }
                        catch {
                            $SiteErrors.Add("Failed to read packageconfiguration\$($Child.Name): $($_.Exception.Message)")
                        }
                    }
                }
            }
        }
        else {
            $SiteErrors.Add("Missing packageconfiguration directory under $PrideRootFull")
        }

        # Discover installed package directories under -PrideRoot (without -Directory so
        # dangling symlinks and stray .install-*/.uninstall-* files are caught too).
        $CandidatePkgDirs = @()
        $RootEntries = @()
        try {
            $RootEntries = @(Get-ChildItem -LiteralPath $PrideRootFull -Force | Sort-Object Name)
        }
        catch {
            $SiteErrors.Add("Failed to enumerate PRIDE root directory ${PrideRootFull}: $($_.Exception.Message)")
        }
        foreach ($Entry in $RootEntries) {
            if ([String]::Equals($Entry.Name, 'packageconfiguration', [StringComparison]::OrdinalIgnoreCase)) { continue }
            if ([String]::Equals($Entry.Name, '.pride-lifecycle.lock', [StringComparison]::OrdinalIgnoreCase)) { continue }
            if (($Entry.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
                $SiteErrors.Add("Symbolic link or junction refused under PRIDE root: $($Entry.Name)")
                continue
            }
            if ($Entry.Name.StartsWith('.install-', [StringComparison]::OrdinalIgnoreCase) `
                -or $Entry.Name.StartsWith('.uninstall-', [StringComparison]::OrdinalIgnoreCase)) {
                $OrphanStagingDirs.Add($Entry.Name)
                continue
            }
            if (-not $Entry.PSIsContainer) { continue }
            $PkgChildren = @()
            try {
                $PkgChildren = @(Get-ChildItem -LiteralPath $Entry.FullName -Force)
            }
            catch {
                $SiteErrors.Add("Failed to inspect directory $($Entry.FullName): $($_.Exception.Message)")
                continue
            }
            $HasAppToml = @($PkgChildren | Where-Object {
                [String]::Equals($_.Name, 'app.toml', [StringComparison]::OrdinalIgnoreCase) -and -not $_.PSIsContainer
            }).Count -gt 0
            if ($HasAppToml) {
                $CandidatePkgDirs += $Entry
            }
        }

        # Enumerate -InputRoot GUID directories once so unreadable input roots are reported once.
        $InputGuidDirs = @()
        if ($InputRootAvailable) {
            try {
                $InputGuidDirs = @(Get-ChildItem -LiteralPath $EffectiveInputRoot -Directory -Force)
            }
            catch {
                $SiteErrors.Add("Failed to enumerate PRIDE input root ${EffectiveInputRoot}: $($_.Exception.Message)")
            }
        }

        $ClaimedXmlNames = New-Object 'System.Collections.Generic.HashSet[string]' ([StringComparer]::OrdinalIgnoreCase)
        $SeenAppIds = New-Object 'System.Collections.Generic.HashSet[string]' ([StringComparer]::OrdinalIgnoreCase)
        $DupAppIdSet = New-Object 'System.Collections.Generic.HashSet[string]' ([StringComparer]::OrdinalIgnoreCase)

        foreach ($PkgDir in $CandidatePkgDirs) {
            # Explicitly initialize every per-package variable so nothing can bleed across packages.
            $PkgErrors = New-Object 'System.Collections.Generic.List[string]'
            $DirName = $PkgDir.Name
            $ManifestPath = Join-Path $PkgDir.FullName 'app.toml'
            $RunnerPath = Join-Path $PkgDir.FullName 'pride-runner.exe'
            $AppId = $null
            $AppVersion = $null
            $RuntimeTier = $null
            $WorkDirName = $null
            $ManifestOk = $false
            $XmlFileName = $null
            $XmlOk = $false
            $SelfCheckOk = $false
            $ActiveJobs = 0
            $InactiveWorkDirs = 0
            $WorkspaceBytes = [int64]0

            $PkgManifestOk = Test-PackageManifestZeroExec $PkgDir.FullName $PkgErrors

            # Claim any XML referencing this install_dir even if PACKAGE-MANIFEST.txt failed so a tampered
            # package isn't misclassified as an unrelated orphan XML.
            $InstallToken = "\$DirName\pride-launch.pl"
            $MatchedXmls = @($XmlEntries | Where-Object {
                $_.Content.IndexOf($InstallToken, [StringComparison]::OrdinalIgnoreCase) -ge 0
            })
            foreach ($Mx in $MatchedXmls) {
                [void]$ClaimedXmlNames.Add($Mx.Name)
            }

            if ($PkgManifestOk) {
                if (-not (Test-Path -LiteralPath $RunnerPath -PathType Leaf)) {
                    $PkgErrors.Add('Missing pride-runner.exe')
                }
                else {
                    $ValRes = Invoke-Runner $RunnerPath @('validate-manifest', '--manifest', $ManifestPath, '--json')
                    if ($ValRes.ExitCode -ne 0) {
                        $PkgErrors.Add("validate-manifest failed (exit $($ValRes.ExitCode)): $($ValRes.Combined.Trim())")
                    }
                    else {
                        try {
                            $ManifestObj = $ValRes.StdOut | ConvertFrom-Json
                            $AppId = [string]$ManifestObj.id
                            $AppVersion = [string]$ManifestObj.version
                            $RuntimeTier = [string]$ManifestObj.runtime_tier
                            $ExpectedInstallDir = [string]$ManifestObj.pride.install_dir
                            $WorkDirName = [string]$ManifestObj.pride.work_dir_name
                            $ManifestOk = $true
                            if (-not [String]::Equals($DirName, $ExpectedInstallDir, [StringComparison]::OrdinalIgnoreCase)) {
                                $PkgErrors.Add("Install directory '$DirName' does not match manifest pride.install_dir '$ExpectedInstallDir'")
                                $ManifestOk = $false
                            }
                            if (-not [string]::IsNullOrWhiteSpace($AppId)) {
                                if (-not $SeenAppIds.Add($AppId) -and $DupAppIdSet.Add($AppId)) {
                                    $DuplicateAppIds.Add($AppId)
                                }
                            }
                        }
                        catch {
                            $PkgErrors.Add("Failed to parse validate-manifest JSON: $($_.Exception.Message)")
                        }
                    }

                    # Verify PRIDE XML registration & exact sync.
                    if ($MatchedXmls.Count -eq 0) {
                        $PkgErrors.Add("No registered PRIDE XML in packageconfiguration\ references '$InstallToken'")
                    }
                    elseif ($MatchedXmls.Count -gt 1) {
                        $PkgErrors.Add("Multiple PRIDE XML files reference '$InstallToken': $(($MatchedXmls | ForEach-Object { $_.Name }) -join ', ')")
                    }
                    else {
                        $XmlFileName = $MatchedXmls[0].Name
                        $XmlRes = Invoke-Runner $RunnerPath @('check-xml', '--manifest', $ManifestPath, '--xml', $MatchedXmls[0].Path)
                        if ($XmlRes.ExitCode -eq 0) {
                            $XmlOk = $true
                        }
                        else {
                            $PkgErrors.Add("PRIDE XML drift detected in packageconfiguration\$XmlFileName (exit $($XmlRes.ExitCode)): $($XmlRes.Combined.Trim())")
                        }
                    }

                    # Run full pride-runner self-check.
                    $ScArgs = @('self-check', '--manifest', $ManifestPath)
                    if ($SkipRamCheck) {
                        $ScArgs += '--skip-ram-check'
                    }
                    $ScRes = Invoke-Runner $RunnerPath $ScArgs
                    if ($ScRes.ExitCode -eq 0) {
                        $SelfCheckOk = $true
                    }
                    else {
                        $PkgErrors.Add("self-check failed (exit $($ScRes.ExitCode)): $($ScRes.Combined.Trim())")
                    }
                }
            }
            else {
                $PkgErrors.Add('Skipped executing pride-runner.exe because PACKAGE-MANIFEST.txt integrity check failed')
            }

            # Count active and completed workspaces under -InputRoot without reading any DICOM/patient data.
            if ($InputRootAvailable -and -not [string]::IsNullOrWhiteSpace($WorkDirName)) {
                foreach ($GuidDir in $InputGuidDirs) {
                    if (($GuidDir.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) { continue }
                    try {
                        $GuidChildren = @(Get-ChildItem -LiteralPath $GuidDir.FullName -Directory -Force)
                    }
                    catch {
                        $PkgErrors.Add("Failed to inspect job directory $($GuidDir.FullName): $($_.Exception.Message)")
                        continue
                    }
                    foreach ($ChildDir in $GuidChildren) {
                        if (-not [String]::Equals($ChildDir.Name, $WorkDirName, [StringComparison]::OrdinalIgnoreCase)) { continue }
                        if (($ChildDir.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) { continue }
                        $WorkPath = $ChildDir.FullName
                        $WorkspaceBytes += Measure-DirectoryRegularBytes $WorkPath $PkgErrors
                        if ($null -ne (Get-Item -LiteralPath (Join-Path $WorkPath '.pride-job-active') -Force -ErrorAction SilentlyContinue)) {
                            $ActiveJobs++
                        }
                        else {
                            $InactiveWorkDirs++
                        }
                    }
                }
            }

            $PkgHealthy = $PkgManifestOk -and $ManifestOk -and $XmlOk -and $SelfCheckOk -and ($PkgErrors.Count -eq 0)
            $PkgStatus = if ($PkgHealthy) { 'healthy' } else { 'unhealthy' }
            $PackageReports.Add([pscustomobject][ordered]@{
                app_id              = $AppId
                version             = $AppVersion
                runtime_tier        = $RuntimeTier
                install_dir         = $DirName
                work_dir_name       = $WorkDirName
                status              = $PkgStatus
                package_manifest_ok = $PkgManifestOk
                manifest_ok         = $ManifestOk
                xml_file            = $XmlFileName
                xml_ok              = $XmlOk
                self_check_ok       = $SelfCheckOk
                active_jobs         = $ActiveJobs
                inactive_work_dirs  = $InactiveWorkDirs
                workspace_bytes     = $WorkspaceBytes
                errors              = $PkgErrors.ToArray()
            })
        }

        foreach ($XmlEntry in $XmlEntries) {
            if (-not $ClaimedXmlNames.Contains($XmlEntry.Name)) {
                # Only unclaimed XMLs invoking pride-launch.pl are orphaned Neurodesk registrations;
                # unrelated third-party/Philips PRIDE XMLs are recorded as informational foreign_xmls.
                if ($XmlEntry.Content.IndexOf('\pride-launch.pl', [StringComparison]::OrdinalIgnoreCase) -ge 0 `
                    -or $XmlEntry.Content.IndexOf('/pride-launch.pl', [StringComparison]::OrdinalIgnoreCase) -ge 0) {
                    $OrphanXmls.Add($XmlEntry.Name)
                }
                else {
                    $ForeignXmls.Add($XmlEntry.Name)
                }
            }
        }
    }
}
finally {
    if ($null -ne $LifecycleLock) {
        $LifecycleLock.Dispose()
    }
}

$InstalledCount = $PackageReports.Count
$HealthyCount = @($PackageReports | Where-Object { $_.status -eq 'healthy' }).Count
$UnhealthyCount = $InstalledCount - $HealthyCount
$HasSiteIssues = ($SiteErrors.Count -gt 0) -or ($OrphanXmls.Count -gt 0) -or ($OrphanStagingDirs.Count -gt 0) -or ($DuplicateAppIds.Count -gt 0)
$OverallStatus = if ($HasSiteIssues -or $UnhealthyCount -gt 0) {
    'unhealthy'
}
elseif ($InstalledCount -eq 0) {
    'empty'
}
else {
    'healthy'
}

$ReportedInputRoot = if ($InputRootAvailable) { $EffectiveInputRoot } else { $null }
$Report = [pscustomobject][ordered]@{
    schema_version      = 1
    status              = $OverallStatus
    pride_root          = $PrideRootFull
    input_root          = $ReportedInputRoot
    installed_count     = $InstalledCount
    healthy_count       = $HealthyCount
    unhealthy_count     = $UnhealthyCount
    duplicate_app_ids   = $DuplicateAppIds.ToArray()
    orphan_xmls         = $OrphanXmls.ToArray()
    foreign_xmls        = $ForeignXmls.ToArray()
    orphan_staging_dirs = $OrphanStagingDirs.ToArray()
    site_errors         = $SiteErrors.ToArray()
    packages            = $PackageReports.ToArray()
}

$ReportJson = $Report | ConvertTo-Json -Depth 6

# Always emit the audit report on stdout before attempting -JsonOut persistence so a file-write
# failure never hides the completed audit results.
if ($Json) {
    Write-Output $ReportJson
}
else {
    Write-Host "Neurodesk PRIDE Site Audit ($PrideRootFull): $($OverallStatus.ToUpperInvariant()) ($HealthyCount/$InstalledCount healthy)"
    foreach ($Pkg in $PackageReports) {
        $IdLabel = if ($Pkg.app_id) { "$($Pkg.app_id) $($Pkg.version)" } else { '<unverified>' }
        $WsNote = if ($InputRootAvailable) { " active=$($Pkg.active_jobs) inactive=$($Pkg.inactive_work_dirs) ($([math]::Round($Pkg.workspace_bytes / 1MB, 1)) MiB)" } else { '' }
        Write-Host ("  [{0}] {1} ({2}) pkg_manifest={3} xml={4} self_check={5}{6}" -f $Pkg.status.ToUpperInvariant(), $IdLabel, $Pkg.install_dir, $Pkg.package_manifest_ok, $Pkg.xml_ok, $Pkg.self_check_ok, $WsNote)
        foreach ($Err in $Pkg.errors) {
            Write-Host "      ERROR: $Err"
        }
    }
    foreach ($Err in $SiteErrors) { Write-Host "  SITE ERROR: $Err" }
    if ($DuplicateAppIds.Count -gt 0) { Write-Host "  DUPLICATE APP IDS: $($DuplicateAppIds -join ', ')" }
    if ($OrphanXmls.Count -gt 0) { Write-Host "  ORPHAN XMLS: $($OrphanXmls -join ', ')" }
    if ($ForeignXmls.Count -gt 0) { Write-Host "  FOREIGN XMLS (non-Neurodesk, ignored): $($ForeignXmls -join ', ')" }
    if ($OrphanStagingDirs.Count -gt 0) { Write-Host "  ORPHAN STAGING DIRS: $($OrphanStagingDirs -join ', ')" }
}

$JsonWriteFailed = $false
if ($JsonOutFull) {
    $Fs = $null
    $CreatedJsonFile = $false
    try {
        # Re-check canonical confinement before creating parent directories as well as after.
        $FinalInputCanon = $InputRootCanon
        if (-not [string]::IsNullOrWhiteSpace($EffectiveInputRoot)) {
            $InputDrive = [IO.Path]::GetPathRoot($EffectiveInputRoot)
            if (-not [string]::IsNullOrEmpty($InputDrive) -and (Test-Path -LiteralPath $InputDrive)) {
                $FinalInputCanon = Resolve-CanonicalFilesystemPath $EffectiveInputRoot
            }
        }
        Assert-JsonOutConfinedOutside $JsonOutFull $PrideRootFull $PrideRootCanon $EffectiveInputRoot $FinalInputCanon

        $JsonParent = Split-Path -Parent $JsonOutFull
        if (-not [string]::IsNullOrWhiteSpace($JsonParent)) {
            [void][IO.Directory]::CreateDirectory($JsonParent)
        }
        if (-not [string]::IsNullOrWhiteSpace($EffectiveInputRoot)) {
            $InputDriveAfter = [IO.Path]::GetPathRoot($EffectiveInputRoot)
            if (-not [string]::IsNullOrEmpty($InputDriveAfter) -and (Test-Path -LiteralPath $InputDriveAfter)) {
                $FinalInputCanon = Resolve-CanonicalFilesystemPath $EffectiveInputRoot
            }
        }
        Assert-JsonOutConfinedOutside $JsonOutFull $PrideRootFull $PrideRootCanon $EffectiveInputRoot $FinalInputCanon

        $Utf8NoBom = New-Object System.Text.UTF8Encoding($false)
        $OutBytes = $Utf8NoBom.GetBytes($ReportJson + "`n")
        # CreateNew guarantees existing files can never be overwritten even under a race.
        $Fs = [IO.FileStream]::new(
            $JsonOutFull,
            [IO.FileMode]::CreateNew,
            [IO.FileAccess]::Write,
            [IO.FileShare]::None
        )
        $CreatedJsonFile = $true
        $Fs.Write($OutBytes, 0, $OutBytes.Length)
        # Flush and close inside try so buffered write/flush failures (e.g. ENOSPC/EFBIG) are
        # caught cleanly instead of escaping finally as a terminating exception.
        $Fs.Flush()
        $Fs.Dispose()
        $Fs = $null
    }
    catch {
        $JsonWriteFailed = $true
        [Console]::Error.WriteLine("ERROR: Failed to write -JsonOut '${JsonOutFull}': $($_.Exception.Message)")
        if ($null -ne $Fs) {
            try { $Fs.Dispose() } catch { }
            $Fs = $null
        }
        if ($CreatedJsonFile) {
            try { Remove-Item -LiteralPath $JsonOutFull -Force -ErrorAction SilentlyContinue } catch { }
        }
    }
    finally {
        if ($null -ne $Fs) {
            try { $Fs.Dispose() } catch { }
            $Fs = $null
        }
    }
}

if ($OverallStatus -ne 'healthy' -or $JsonWriteFailed) {
    exit 1
}
exit 0
