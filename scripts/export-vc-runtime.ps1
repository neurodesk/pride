<#
.SYNOPSIS
Stage the 8 Microsoft Visual C++ 14.40+ redistributable runtime DLLs, Microsoft's official
redistribution notice/license, and a pinned SHA-256 checksum manifest (`vc-runtime.sha256`)
for reproducible offline `-VcRuntimeDir` + `-VcRuntimeChecksums` SynthSeg bundle builds.

.EXAMPLE
# Recommended reproducible release mode: extract from immutable SHA-256-pinned Microsoft VC++ 14.44.35211.0 installer
./scripts/export-vc-runtime.ps1 -FromPinnedRedist -OutDir dist\vc-runtime -Force
./scripts/build-bundle.ps1 -App synthseg `
    -VcRuntimeDir dist\vc-runtime `
    -VcRuntimeChecksums packaging\vc-runtime\vc-runtime-14.44.35211.0.sha256 `
    -OutDir dist\synthseg -Zip dist\neurodesk-pride-synthseg-windows-x64.zip -Force
#>
param(
    [Parameter(Mandatory = $true)]
    [string]$OutDir,
    [switch]$FromPinnedRedist,
    [string]$DownloadCacheDir,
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

# Immutable Microsoft Visual C++ Redistributable 14.44.35211.0 (x64) coordinates
$PinnedVcRedistUrl    = 'https://download.visualstudio.microsoft.com/download/pr/73aabf2e-9532-4f68-99f7-3247081a619c/CC0FF0EB1DC3F5188AE6300FAEF32BF5BEEBA4BDD6E8E445A9184072096B713B/VC_redist.x64.exe'
$PinnedVcRedistSha256 = 'CC0FF0EB1DC3F5188AE6300FAEF32BF5BEEBA4BDD6E8E445A9184072096B713B'

$RepoRoot = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).Path
$PinnedChecksumsFile = Join-Path $RepoRoot 'packaging\vc-runtime\vc-runtime-14.44.35211.0.sha256'
$PinnedNoticeFile    = Join-Path $RepoRoot 'packaging\vc-runtime\VC_REDIST_NOTICE.txt'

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

function Assert-MicrosoftAuthenticode([string]$FilePath) {
    if ([bool](Get-Variable -Name IsLinux -ValueOnly -ErrorAction SilentlyContinue)) {
        return
    }
    $Sig = Get-AuthenticodeSignature -LiteralPath $FilePath
    if ($Sig.Status -ne 'Valid') {
        throw "Authenticode signature check failed for ${FilePath}: Status=$($Sig.Status) ($($Sig.StatusMessage))"
    }
    $Subject = if ($Sig.SignerCertificate) { $Sig.SignerCertificate.Subject } else { '' }
    $AllowedCn = $Subject -match '(^|,\s*)CN=(Microsoft Corporation|Microsoft Windows Software Compatibility Publisher|Microsoft Windows)(,|$)'
    $AllowedOrg = $Subject -match '(^|,\s*)O=Microsoft Corporation(,|$)'
    if (-not ($AllowedCn -and $AllowedOrg)) {
        throw "Unexpected Authenticode signer for ${FilePath}: '$Subject' (expected a valid Microsoft Corporation Authenticode certificate)"
    }
}

function Find-SevenZipExe {
    $Cmd = Get-Command '7z.exe' -ErrorAction SilentlyContinue
    if ($Cmd) { return $Cmd.Source }
    $DefaultPath = Join-Path $env:ProgramFiles '7-Zip\7z.exe'
    if (Test-Path -LiteralPath $DefaultPath -PathType Leaf) { return $DefaultPath }
    throw '7z.exe is required for -FromPinnedRedist extraction (not found in PATH or Program Files\7-Zip)'
}

function Find-VsInstallPath {
    $VsWhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
    if (-not (Test-Path -LiteralPath $VsWhere -PathType Leaf)) {
        throw 'vswhere.exe not found; pass -FromPinnedRedist or -SourceCrtDir explicitly'
    }
    $VsPath = & $VsWhere -latest -products * -property installationPath
    if ([string]::IsNullOrWhiteSpace($VsPath)) {
        throw 'Visual Studio installation not found; pass -FromPinnedRedist or -SourceCrtDir explicitly'
    }
    return $VsPath
}

function Extract-EmbeddedCabsFromBurnExe([string]$ExePath, [string]$WorkDir, [string]$SevenZip) {
    $Bytes = [IO.File]::ReadAllBytes($ExePath)
    $OuterDir = Join-Path $WorkDir 'outer'
    $InnerDir = Join-Path $WorkDir 'inner'
    [void][IO.Directory]::CreateDirectory($OuterDir)
    [void][IO.Directory]::CreateDirectory($InnerDir)

    $CabIdx = 0
    for ($i = 0; $i -le ($Bytes.Length - 16); $i++) {
        if ($Bytes[$i] -eq 0x4D -and $Bytes[$i + 1] -eq 0x53 -and $Bytes[$i + 2] -eq 0x43 -and $Bytes[$i + 3] -eq 0x46 `
            -and $Bytes[$i + 4] -eq 0 -and $Bytes[$i + 5] -eq 0 -and $Bytes[$i + 6] -eq 0 -and $Bytes[$i + 7] -eq 0) {
            $CabSize = [BitConverter]::ToUInt32($Bytes, $i + 8)
            if ($CabSize -ge 64 -and ($i + $CabSize) -le $Bytes.Length) {
                $CabFile = Join-Path $OuterDir ("part_$CabIdx.cab")
                $Fs = [IO.File]::Create($CabFile)
                try {
                    $Fs.Write($Bytes, $i, [int]$CabSize)
                }
                finally {
                    $Fs.Dispose()
                }
                $SubDir = Join-Path $OuterDir ("ext_$CabIdx")
                & $SevenZip x -y "-o$SubDir" $CabFile | Out-Null
                $CabIdx++
            }
        }
    }

    # Extract every inner MSCF CAB discovered in the Burn payload.
    $InnerIdx = 0
    Get-ChildItem -LiteralPath $OuterDir -Recurse -File | ForEach-Object {
        if ($_.Extension -eq '.cab' -or $_.Length -lt 16) { return }
        $Magic = New-Object byte[] 4
        $Fs = [IO.File]::OpenRead($_.FullName)
        try {
            $Read = $Fs.Read($Magic, 0, 4)
        }
        finally {
            $Fs.Dispose()
        }
        if ($Read -eq 4 -and $Magic[0] -eq 0x4D -and $Magic[1] -eq 0x53 -and $Magic[2] -eq 0x43 -and $Magic[3] -eq 0x46) {
            $Dest = Join-Path $InnerDir ("in_$InnerIdx")
            & $SevenZip x -y "-o$Dest" $_.FullName | Out-Null
            $InnerIdx++
        }
    }
    return $InnerDir
}

$OutDirFull = Resolve-FullNormalizedPath $OutDir
Assert-NoReparsePointInPath $OutDirFull 'output directory'
if ((Test-Path -LiteralPath $OutDirFull) -and -not $Force) {
    throw "Output directory '$OutDir' already exists; pass -Force to replace it"
}

$OutParent = Split-Path -Parent $OutDirFull
if ([string]::IsNullOrEmpty($OutParent)) { $OutParent = Resolve-FullNormalizedPath '.' }
Assert-NoReparsePointInPath $OutParent 'output parent directory'
[void][IO.Directory]::CreateDirectory($OutParent)
$StageDir  = Join-Path $OutParent ('.vc-stage-' + [Guid]::NewGuid().ToString('N'))
$WorkDir   = Join-Path $OutParent ('.vc-work-' + [Guid]::NewGuid().ToString('N'))
$BackupDir = Join-Path $OutParent ('.vc-backup-' + [Guid]::NewGuid().ToString('N'))

try {
    [void][IO.Directory]::CreateDirectory($StageDir)
    [void][IO.Directory]::CreateDirectory($WorkDir)

    if ($FromPinnedRedist) {
        if (-not [string]::IsNullOrWhiteSpace($SourceCrtDir)) {
            throw 'Pass either -FromPinnedRedist or -SourceCrtDir, not both'
        }
        if (-not (Test-Path -LiteralPath $PinnedChecksumsFile -PathType Leaf)) {
            throw "Committed VC++ checksum manifest not found: $PinnedChecksumsFile"
        }
        if (-not (Test-Path -LiteralPath $PinnedNoticeFile -PathType Leaf)) {
            throw "Committed VC++ notice file not found: $PinnedNoticeFile"
        }
        $SevenZip = Find-SevenZipExe
        $CacheDir = if ([string]::IsNullOrWhiteSpace($DownloadCacheDir)) {
            Join-Path $WorkDir 'dl-cache'
        } else {
            Resolve-FullNormalizedPath $DownloadCacheDir
        }
        Assert-NoReparsePointInPath $CacheDir 'download cache directory'
        [void][IO.Directory]::CreateDirectory($CacheDir)
        $CachedExe = Join-Path $CacheDir 'VC_redist-14.44.35211.0.x64.exe'
        if (-not (Test-Path -LiteralPath $CachedExe -PathType Leaf) `
            -or (Get-FileHash -LiteralPath $CachedExe -Algorithm SHA256).Hash.ToUpperInvariant() -ne $PinnedVcRedistSha256) {
            Write-Host "Downloading pinned Microsoft VC++ Redistributable 14.44.35211.0 from $PinnedVcRedistUrl"
            $TmpDl = Join-Path $WorkDir 'VC_redist.x64.exe.dl'
            Invoke-WebRequest -Uri $PinnedVcRedistUrl -OutFile $TmpDl
            $DlSha = (Get-FileHash -LiteralPath $TmpDl -Algorithm SHA256).Hash.ToUpperInvariant()
            if ($DlSha -ne $PinnedVcRedistSha256) {
                throw "SHA-256 mismatch for VC_redist.x64.exe: expected $PinnedVcRedistSha256, got $DlSha"
            }
            Copy-Item -LiteralPath $TmpDl -Destination $CachedExe -Force
        }
        $PrivateExe = Join-Path $WorkDir 'VC_redist.x64.exe'
        Copy-Item -LiteralPath $CachedExe -Destination $PrivateExe -Force
        $VerifiedExeSha = (Get-FileHash -LiteralPath $PrivateExe -Algorithm SHA256).Hash.ToUpperInvariant()
        if ($VerifiedExeSha -ne $PinnedVcRedistSha256) {
            throw "SHA-256 mismatch on private copy of VC_redist.x64.exe: expected $PinnedVcRedistSha256, got $VerifiedExeSha"
        }
        Assert-MicrosoftAuthenticode $PrivateExe

        $InnerDir = Extract-EmbeddedCabsFromBurnExe -ExePath $PrivateExe -WorkDir $WorkDir -SevenZip $SevenZip

        foreach ($Dll in $VcDlls) {
            $Amd64Name = "${Dll}_amd64"
            $Matches = @(Get-ChildItem -LiteralPath $InnerDir -Recurse -File -Filter $Amd64Name)
            if ($Matches.Count -eq 0) {
                throw "Expected x64 VC++ DLL '$Amd64Name' not found inside pinned VC_redist.x64.exe payload"
            }
            $Dst = Join-Path $StageDir $Dll
            Copy-Item -LiteralPath $Matches[0].FullName -Destination $Dst -Force
            Assert-MicrosoftAuthenticode $Dst
        }
        Copy-Item -LiteralPath $PinnedNoticeFile -Destination (Join-Path $StageDir $VcNoticeName) -Force

        # Verify every extracted file strictly against the committed packaging\vc-runtime\vc-runtime-14.44.35211.0.sha256!
        foreach ($Line in Get-Content -LiteralPath $PinnedChecksumsFile) {
            $Trimmed = $Line.Trim()
            if ([string]::IsNullOrWhiteSpace($Trimmed) -or $Trimmed.StartsWith('#')) { continue }
            if ($Trimmed -notmatch '^([0-9A-Fa-f]{64})  ([A-Za-z0-9_.-]+)$') {
                throw "Malformed line in ${PinnedChecksumsFile}: $Line"
            }
            $ExpectedHash = $Matches[1].ToUpperInvariant()
            $FileName = $Matches[2]
            $StagedPath = Join-Path $StageDir $FileName
            if (-not (Test-Path -LiteralPath $StagedPath -PathType Leaf)) {
                throw "Missing extracted file '$FileName' listed in $PinnedChecksumsFile"
            }
            $ActualHash = (Get-FileHash -LiteralPath $StagedPath -Algorithm SHA256).Hash.ToUpperInvariant()
            if ($ActualHash -ne $ExpectedHash) {
                throw "SHA-256 mismatch for extracted '${FileName}': expected $ExpectedHash, got $ActualHash"
            }
        }
        Copy-Item -LiteralPath $PinnedChecksumsFile -Destination (Join-Path $StageDir 'vc-runtime.sha256') -Force
    }
    else {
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
        Assert-NoReparsePointInPath $SourceCrtFull 'source CRT directory'
        if (-not (Test-Path -LiteralPath $SourceCrtFull -PathType Container)) {
            throw "Source CRT directory not found: $SourceCrtDir"
        }
        if (Test-PathsOverlap $OutDirFull $SourceCrtFull) {
            throw "-OutDir '$OutDir' must not equal, contain, or reside inside -SourceCrtDir '$SourceCrtDir'"
        }

        foreach ($Dll in $VcDlls) {
            $Src = Join-Path $SourceCrtFull $Dll
            Assert-NoReparsePointInPath $Src "source VC++ DLL $Dll"
            if (-not (Test-Path -LiteralPath $Src -PathType Leaf)) {
                throw "Missing required VC++ runtime DLL: $Src"
            }
            $Dst = Join-Path $StageDir $Dll
            Copy-Item -LiteralPath $Src -Destination $Dst
            Assert-MicrosoftAuthenticode $Dst
        }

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
        $MsvcpInfo = (Get-Item -LiteralPath (Join-Path $StageDir 'msvcp140.dll')).VersionInfo
        $LocalVer = [version]('{0}.{1}.{2}.{3}' -f $MsvcpInfo.FileMajorPart, $MsvcpInfo.FileMinorPart, $MsvcpInfo.FileBuildPart, $MsvcpInfo.FilePrivatePart)
        if ($OfficialLicense) {
            $Header = @(
                "Microsoft Visual C++ Redistributable Runtime DLLs ($LocalVer)"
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
                "Microsoft Visual C++ Redistributable Runtime DLLs ($LocalVer)"
                'Unmodified redistributable files from Visual Studio 2022 VC\Redist\MSVC deployed app-locally.'
                'Redistributed under Microsoft Visual Studio 2022 redistribution terms:'
                'https://learn.microsoft.com/visualstudio/releases/2022/redistribution'
            )
            Set-Content -LiteralPath $NoticeDst -Value $FallbackNotice -Encoding UTF8
        }

        $ManifestLines = @(
            "# Pinned Microsoft Visual C++ Redistributable Runtime checksums ($LocalVer)"
        )
        foreach ($FileName in ($VcDlls + $VcNoticeName)) {
            $Full = Join-Path $StageDir $FileName
            $Hash = (Get-FileHash -LiteralPath $Full -Algorithm SHA256).Hash.ToUpperInvariant()
            $ManifestLines += ('{0}  {1}' -f $Hash, $FileName)
        }
        Set-Content -LiteralPath (Join-Path $StageDir 'vc-runtime.sha256') -Value $ManifestLines -Encoding UTF8
    }

    $MsvcpPath = Join-Path $StageDir 'msvcp140.dll'
    $Info = (Get-Item -LiteralPath $MsvcpPath).VersionInfo
    $VcVersion = [version]('{0}.{1}.{2}.{3}' -f $Info.FileMajorPart, $Info.FileMinorPart, $Info.FileBuildPart, $Info.FilePrivatePart)
    if ($VcVersion -lt $MinimumVcRuntime) {
        throw "Visual C++ runtime $VcVersion is older than required $MinimumVcRuntime"
    }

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
    if (Test-Path -LiteralPath $WorkDir) {
        Remove-Item -LiteralPath $WorkDir -Recurse -Force
    }
}

$ChecksumPath = Join-Path $OutDirFull 'vc-runtime.sha256'
Write-Host "Staged Authenticode- and SHA-256-verified VC++ $VcVersion runtime DLLs to $OutDirFull"
Write-Host "Use with: ./scripts/build-bundle.ps1 -App synthseg -VcRuntimeDir `"$OutDirFull`" -VcRuntimeChecksums `"$ChecksumPath`" ..."
