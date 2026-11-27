<#
.SYNOPSIS
Stage the 8 Microsoft Visual C++ 14.40+ redistributable runtime DLLs, Microsoft's official
redistribution notice/license, and a pinned SHA-256 checksum manifest (`vc-runtime.sha256`)
for reproducible offline `-VcRuntimeDir` + `-VcRuntimeChecksums` SynthSeg bundle builds.

.EXAMPLE
./scripts/export-vc-runtime.ps1 -OutDir dist\vc-runtime-14.42
./scripts/build-bundle.ps1 -App synthseg `
    -VcRuntimeDir dist\vc-runtime-14.42 `
    -VcRuntimeChecksums dist\vc-runtime-14.42\vc-runtime.sha256 `
    -OutDir dist\synthseg -Zip dist\neurodesk-pride-synthseg-windows-x64.zip -Force
#>
param(
    [Parameter(Mandatory = $true)]
    [string]$OutDir,
    [string]$SourceCrtDir,
    [switch]$Force
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$MinimumVcRuntime = [version]'14.40.0.0'
$VcDlls = @(
    'msvcp140.dll', 'msvcp140_1.dll', 'msvcp140_2.dll',
    'msvcp140_atomic_wait.dll', 'msvcp140_codecvt_ids.dll',
    'vcruntime140.dll', 'vcruntime140_1.dll', 'concrt140.dll'
)
$VcNoticeName = 'VC_REDIST_NOTICE.txt'

function Resolve-FullNormalizedPath([string]$RawPath) {
    $Resolved = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($RawPath)
    $Full = [IO.Path]::GetFullPath($Resolved)
    $Root = [IO.Path]::GetPathRoot($Full)
    if (-not [string]::IsNullOrEmpty($Root) -and $Full.Length -gt $Root.Length) {
        return $Full.TrimEnd('\', '/')
    }
    return $Full
}

function Assert-NoReparsePointInPath([string]$FullPath, [string]$Label) {
    $Root = [IO.Path]::GetPathRoot($FullPath)
    if ([string]::IsNullOrEmpty($Root)) {
        throw "Could not determine root for ${Label}: $FullPath"
    }
    $Remainder = $FullPath.Substring($Root.Length)
    $Segments = @($Remainder -split '[\\/]' | Where-Object { -not [string]::IsNullOrEmpty($_) })
    $Current = $Root
    foreach ($Seg in $Segments) {
        $Current = Join-Path $Current $Seg
        if (Test-Path -LiteralPath $Current) {
            $Item = Get-Item -LiteralPath $Current -Force
            if (($Item.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
                throw "Symbolic link or junction refused in $Label path component: $Current"
            }
        }
    }
}

function Test-PathsOverlap([string]$A, [string]$B) {
    $Cmp = [StringComparison]::OrdinalIgnoreCase
    if ([String]::Equals($A, $B, $Cmp)) { return $true }
    $ASep = $A.TrimEnd('\', '/') + [IO.Path]::DirectorySeparatorChar
    $BSep = $B.TrimEnd('\', '/') + [IO.Path]::DirectorySeparatorChar
    return $A.StartsWith($BSep, $Cmp) -or $B.StartsWith($ASep, $Cmp)
}

function Find-VsInstallPath {
    $VsWhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
    if (-not (Test-Path -LiteralPath $VsWhere -PathType Leaf)) {
        throw 'vswhere.exe not found; pass -SourceCrtDir explicitly'
    }
    $VsPath = & $VsWhere -latest -products * -property installationPath
    if ([string]::IsNullOrWhiteSpace($VsPath)) {
        throw 'Visual Studio installation not found; pass -SourceCrtDir explicitly'
    }
    return $VsPath
}

$VsPath = $null
if ([string]::IsNullOrWhiteSpace($SourceCrtDir)) {
    $VsPath = Find-VsInstallPath
    $Candidates = @(Get-ChildItem -Path (Join-Path $VsPath 'VC\Redist\MSVC\*\x64\Microsoft.VC14*.CRT') -Directory)
    if ($Candidates.Count -eq 0) {
        throw "No Microsoft.VC14x.CRT redistributable found under $VsPath"
    }
    $SourceCrtDir = $Candidates |
        Sort-Object {
            $Info = (Get-Item -LiteralPath (Join-Path $_.FullName 'msvcp140.dll')).VersionInfo
            [version]('{0}.{1}.{2}.{3}' -f $Info.FileMajorPart, $Info.FileMinorPart, $Info.FileBuildPart, $Info.FilePrivatePart)
        } |
        Select-Object -Last 1 -ExpandProperty FullName
}

$SourceCrtFull = Resolve-FullNormalizedPath $SourceCrtDir
$OutDirFull = Resolve-FullNormalizedPath $OutDir
Assert-NoReparsePointInPath $SourceCrtFull 'source CRT directory'
Assert-NoReparsePointInPath $OutDirFull 'output directory'

if (-not (Test-Path -LiteralPath $SourceCrtFull -PathType Container)) {
    throw "Source CRT directory not found: $SourceCrtDir"
}
if (Test-PathsOverlap $OutDirFull $SourceCrtFull) {
    throw "-OutDir '$OutDir' must not equal, contain, or reside inside -SourceCrtDir '$SourceCrtDir'"
}
if ((Test-Path -LiteralPath $OutDirFull) -and -not $Force) {
    throw "Output directory '$OutDir' already exists; pass -Force to replace it"
}

$MsvcpPath = Join-Path $SourceCrtFull 'msvcp140.dll'
if (-not (Test-Path -LiteralPath $MsvcpPath -PathType Leaf)) {
    throw "msvcp140.dll not found under $SourceCrtFull"
}
$Info = (Get-Item -LiteralPath $MsvcpPath).VersionInfo
$VcVersion = [version]('{0}.{1}.{2}.{3}' -f $Info.FileMajorPart, $Info.FileMinorPart, $Info.FileBuildPart, $Info.FilePrivatePart)
if ($VcVersion -lt $MinimumVcRuntime) {
    throw "Visual C++ runtime $VcVersion in $SourceCrtFull is older than required $MinimumVcRuntime"
}

# Stage everything into a private sibling directory BEFORE replacing $OutDirFull.
$OutParent = Split-Path -Parent $OutDirFull
if ([string]::IsNullOrEmpty($OutParent)) { $OutParent = Resolve-FullNormalizedPath '.' }
Assert-NoReparsePointInPath $OutParent 'output parent directory'
[void][IO.Directory]::CreateDirectory($OutParent)
$StageDir = Join-Path $OutParent ('.vc-stage-' + [Guid]::NewGuid().ToString('N'))
$BackupDir = Join-Path $OutParent ('.vc-backup-' + [Guid]::NewGuid().ToString('N'))

try {
    [void][IO.Directory]::CreateDirectory($StageDir)

    foreach ($Dll in $VcDlls) {
        $Src = Join-Path $SourceCrtFull $Dll
        Assert-NoReparsePointInPath $Src "source VC++ DLL $Dll"
        if (-not (Test-Path -LiteralPath $Src -PathType Leaf)) {
            throw "Missing required VC++ runtime DLL: $Src"
        }
        Copy-Item -LiteralPath $Src -Destination (Join-Path $StageDir $Dll)
    }

    # Copy Microsoft's official Visual Studio redistribution license text when available.
    $NoticeDst = Join-Path $StageDir $VcNoticeName
    $OfficialLicense = $null
    if ($VsPath) {
        $CandidateNotices = @(
            (Join-Path $VsPath 'Licenses\1033\License.txt'),
            (Join-Path $VsPath 'Licenses\1033\redist.txt'),
            (Join-Path $VsPath 'Common7\IDE\Redist.txt')
        )
        $OfficialLicense = $CandidateNotices | Where-Object { Test-Path -LiteralPath $_ -PathType Leaf } | Select-Object -First 1
    }
    if ($OfficialLicense) {
        $Header = @(
            "Microsoft Visual C++ Redistributable Runtime DLLs ($VcVersion)"
            "Source CRT directory: $SourceCrtFull"
            "Official license text copied from: $OfficialLicense"
            '=============================================================================='
            ''
        )
        $Body = Get-Content -LiteralPath $OfficialLicense -Raw -Encoding UTF8
        Set-Content -LiteralPath $NoticeDst -Value (($Header -join "`n") + $Body) -Encoding UTF8
    }
    else {
        $FallbackNotice = @(
            "Microsoft Visual C++ Redistributable Runtime DLLs ($VcVersion)"
            'Unmodified redistributable files from Visual Studio 2022 VC\Redist\MSVC deployed app-locally.'
            'Redistributed under Microsoft Visual Studio 2022 redistribution terms:'
            'https://learn.microsoft.com/visualstudio/releases/2022/redistribution'
        )
        Set-Content -LiteralPath $NoticeDst -Value $FallbackNotice -Encoding UTF8
    }

    $ManifestLines = @(
        "# Pinned Microsoft Visual C++ Redistributable Runtime checksums ($VcVersion)"
    )
    foreach ($FileName in ($VcDlls + $VcNoticeName)) {
        $Full = Join-Path $StageDir $FileName
        $Hash = (Get-FileHash -LiteralPath $Full -Algorithm SHA256).Hash.ToUpperInvariant()
        $ManifestLines += ('{0}  {1}' -f $Hash, $FileName)
    }
    Set-Content -LiteralPath (Join-Path $StageDir 'vc-runtime.sha256') -Value $ManifestLines -Encoding UTF8

    $BackedUp = $false
    if ($Force -and (Test-Path -LiteralPath $OutDirFull)) {
        [IO.Directory]::Move($OutDirFull, $BackupDir)
        $BackedUp = $true
    }
    try {
        [IO.Directory]::Move($StageDir, $OutDirFull)
    }
    catch {
        if ($BackedUp -and (Test-Path -LiteralPath $BackupDir) -and -not (Test-Path -LiteralPath $OutDirFull)) {
            [IO.Directory]::Move($BackupDir, $OutDirFull)
        }
        throw
    }
    if ($BackedUp -and (Test-Path -LiteralPath $BackupDir)) {
        Remove-Item -LiteralPath $BackupDir -Recurse -Force
    }
}
finally {
    if (Test-Path -LiteralPath $StageDir) {
        Remove-Item -LiteralPath $StageDir -Recurse -Force
    }
}

$ChecksumPath = Join-Path $OutDirFull 'vc-runtime.sha256'
Write-Host "Staged VC++ $VcVersion runtime DLLs + pinned checksums to $OutDirFull"
Write-Host "Use with: ./scripts/build-bundle.ps1 -App synthseg -VcRuntimeDir `"$OutDirFull`" -VcRuntimeChecksums `"$ChecksumPath`" ..."
