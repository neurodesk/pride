param(
    [Parameter(Mandatory = $true)]
    # Only apps whose runtime assets and adapters are implemented may be packaged.
    [ValidateSet('probe')]
    [string]$App,
    [string]$OutDir = "dist\neurodesk-pride-$App",
    [string]$RunnerExe = "target\release\pride-runner.exe",
    [string]$VcRuntimeDir,
    [string]$VcRuntimeChecksums,
    [string]$Zip,
    [switch]$Force
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

function Resolve-PSProviderPath([string]$RawPath) {
    return $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($RawPath)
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

# Resolve every path once against PowerShell's current filesystem location (never process CWD).
$OutDirFull = Resolve-PSProviderPath $OutDir
$RunnerExeFull = Resolve-PSProviderPath $RunnerExe
$AppDirFull = Resolve-PSProviderPath (Join-Path 'apps' $App)
$ManifestPathFull = Join-Path $AppDirFull 'app.toml'
$PerlLaunchFull = Resolve-PSProviderPath (Join-Path 'perl' 'pride-launch.pl')
$LicenseFull = Resolve-PSProviderPath 'LICENSE'
$NoticesFull = Resolve-PSProviderPath 'THIRD_PARTY_NOTICES.txt'
$ZipFull = if ($Zip) { Resolve-PSProviderPath $Zip } else { $null }
$VcRuntimeDirFull = if ($VcRuntimeDir) { Resolve-PSProviderPath $VcRuntimeDir } else { $null }
$VcRuntimeChecksumsFull = if ($VcRuntimeChecksums) { Resolve-PSProviderPath $VcRuntimeChecksums } else { $null }

if (-not (Test-Path -LiteralPath $RunnerExeFull -PathType Leaf)) {
    throw "Runner executable not found: $RunnerExe (run: cargo build --release --locked)"
}
if (-not (Test-Path -LiteralPath $ManifestPathFull -PathType Leaf)) {
    throw "App manifest not found: $ManifestPathFull"
}
$XmlFiles = @(Get-ChildItem -LiteralPath $AppDirFull -Filter '*.xml')
if ($XmlFiles.Count -ne 1) {
    throw "Expected exactly one PRIDE XML file in $AppDirFull; found $($XmlFiles.Count)"
}
if (-not (Test-Path -LiteralPath $NoticesFull -PathType Leaf)) {
    throw "Required third-party notices file not found: $NoticesFull"
}

if ((Test-Path -LiteralPath $OutDirFull) -and -not $Force) {
    $Existing = @(Get-ChildItem -LiteralPath $OutDirFull -Force)
    if ($Existing.Count -gt 0) {
        throw "Output directory '$OutDir' is not empty; pass -Force to replace it"
    }
}
if ($ZipFull -and (Test-Path -LiteralPath $ZipFull) -and -not $Force) {
    throw "Zip archive '$Zip' already exists; pass -Force to overwrite it"
}

# Validate all VC++ runtime inputs and pinned checksums BEFORE mutating any output path.
$MinimumVcRuntime = [version]'14.40.0.0'
$VcDlls = @(
    'msvcp140.dll', 'msvcp140_1.dll', 'msvcp140_2.dll',
    'msvcp140_atomic_wait.dll', 'msvcp140_codecvt_ids.dll',
    'vcruntime140.dll', 'vcruntime140_1.dll', 'concrt140.dll'
)
$VcNoticeName = 'VC_REDIST_NOTICE.txt'
$ExpectedVcFiles = @($VcDlls + $VcNoticeName)
$PinnedVcHashes = @{}

if ($VcRuntimeChecksumsFull -and [string]::IsNullOrWhiteSpace($VcRuntimeDirFull)) {
    throw "-VcRuntimeChecksums requires -VcRuntimeDir"
}

if ($VcRuntimeDirFull) {
    if ([string]::IsNullOrWhiteSpace($VcRuntimeChecksumsFull)) {
        throw "-VcRuntimeChecksums (pinned SHA-256 manifest covering all 8 VC++ runtime DLLs and VC_REDIST_NOTICE.txt) is required when -VcRuntimeDir is set"
    }
    if (-not (Test-Path -LiteralPath $VcRuntimeDirFull -PathType Container)) {
        throw "VC++ runtime directory not found: $VcRuntimeDir"
    }
    if (-not (Test-Path -LiteralPath $VcRuntimeChecksumsFull -PathType Leaf)) {
        throw "VC++ runtime checksum manifest not found: $VcRuntimeChecksums"
    }
    Assert-NoReparsePointInPath $VcRuntimeDirFull 'VC++ runtime directory'
    Assert-NoReparsePointInPath $VcRuntimeChecksumsFull 'VC++ runtime checksum manifest'

    $ExpectedSet = @{}
    foreach ($Name in $ExpectedVcFiles) { $ExpectedSet[$Name.ToLowerInvariant()] = $Name }

    foreach ($Line in Get-Content -LiteralPath $VcRuntimeChecksumsFull) {
        $Trimmed = $Line.Trim()
        if ([string]::IsNullOrWhiteSpace($Trimmed) -or $Trimmed.StartsWith('#')) { continue }
        if ($Trimmed -notmatch '^([0-9A-Fa-f]{64})  ([A-Za-z0-9_.-]+)$') {
            throw "Malformed line in VC++ runtime checksum manifest ${VcRuntimeChecksums}: $Line"
        }
        $Hash = $Matches[1].ToUpperInvariant()
        $FileName = $Matches[2]
        $Key = $FileName.ToLowerInvariant()
        if (-not $ExpectedSet.ContainsKey($Key)) {
            throw "Unexpected file '$FileName' in VC++ runtime checksum manifest $VcRuntimeChecksums"
        }
        if ($PinnedVcHashes.ContainsKey($Key)) {
            throw "Duplicate entry '$FileName' in VC++ runtime checksum manifest $VcRuntimeChecksums"
        }
        $PinnedVcHashes[$Key] = $Hash
    }
    foreach ($Name in $ExpectedVcFiles) {
        if (-not $PinnedVcHashes.ContainsKey($Name.ToLowerInvariant())) {
            throw "Missing pinned SHA-256 entry for '$Name' in $VcRuntimeChecksums"
        }
    }
    foreach ($FileName in $ExpectedVcFiles) {
        $SrcPath = Join-Path $VcRuntimeDirFull $FileName
        if (-not (Test-Path -LiteralPath $SrcPath -PathType Leaf)) {
            throw "Required VC++ runtime file not found: $SrcPath"
        }
        Assert-NoReparsePointInPath $SrcPath "VC++ runtime input $FileName"
    }
}

& $RunnerExeFull validate-manifest --manifest $ManifestPathFull
if ($LASTEXITCODE -ne 0) { throw "Manifest validation failed for $ManifestPathFull" }
& $RunnerExeFull check-xml --manifest $ManifestPathFull --xml $XmlFiles[0].FullName
if ($LASTEXITCODE -ne 0) { throw "PRIDE XML is out of sync with $ManifestPathFull" }

$InstallDirMatch = Select-String -LiteralPath $ManifestPathFull -Pattern '^\s*install_dir\s*=\s*"([^"]+)"' | Select-Object -First 1
if (-not $InstallDirMatch) { throw "Could not find install_dir in $ManifestPathFull" }
$InstallDirName = $InstallDirMatch.Matches[0].Groups[1].Value

# Build and verify everything inside a private staging directory before touching $OutDirFull.
$OutParent = Split-Path -Parent $OutDirFull
if ([string]::IsNullOrEmpty($OutParent)) { $OutParent = Resolve-PSProviderPath '.' }
Assert-NoReparsePointInPath $OutParent 'output parent directory'
Assert-NoReparsePointInPath $OutDirFull 'output directory'
New-Item -ItemType Directory -Force $OutParent | Out-Null
$StageDir = Join-Path $OutParent ('.stage-' + [Guid]::NewGuid().ToString('N'))
$BackupDir = Join-Path $OutParent ('.backup-' + [Guid]::NewGuid().ToString('N'))

try {
    $PackageDir = Join-Path $StageDir $InstallDirName
    $ConfigDir  = Join-Path $StageDir 'packageconfiguration'
    New-Item -ItemType Directory -Force $PackageDir, $ConfigDir | Out-Null

    Copy-Item -LiteralPath $PerlLaunchFull -Destination $PackageDir
    Copy-Item -LiteralPath $ManifestPathFull -Destination (Join-Path $PackageDir 'app.toml')
    Copy-Item -LiteralPath $RunnerExeFull -Destination (Join-Path $PackageDir 'pride-runner.exe')
    Copy-Item -LiteralPath $LicenseFull -Destination (Join-Path $PackageDir 'neurodesk-pride.LICENSE')
    Copy-Item -LiteralPath $NoticesFull -Destination (Join-Path $PackageDir 'THIRD_PARTY_NOTICES.txt')
    Copy-Item -LiteralPath $XmlFiles[0].FullName -Destination $ConfigDir

    if ($VcRuntimeDirFull) {
        # Copy first, then verify the staged bytes (size, version, and SHA-256) against the
        # pinned checksums so a concurrent modification in $VcRuntimeDir cannot enter the bundle.
        foreach ($FileName in $ExpectedVcFiles) {
            $SrcPath = Join-Path $VcRuntimeDirFull $FileName
            $DstPath = Join-Path $PackageDir $FileName
            Copy-Item -LiteralPath $SrcPath -Destination $DstPath
            $StagedItem = Get-Item -LiteralPath $DstPath -Force
            if (($StagedItem.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
                throw "Staged VC++ runtime file must not be a symbolic link or junction: $DstPath"
            }
            if ($FileName -ieq $VcNoticeName -and $StagedItem.Length -eq 0) {
                throw "VC++ redistributable notice file must not be empty: $DstPath"
            }
            $StagedHash = (Get-FileHash -LiteralPath $DstPath -Algorithm SHA256).Hash.ToUpperInvariant()
            $ExpectedHash = $PinnedVcHashes[$FileName.ToLowerInvariant()]
            if ($StagedHash -ne $ExpectedHash) {
                throw "SHA-256 mismatch for staged VC++ runtime file ${FileName}: expected $ExpectedHash, got $StagedHash"
            }
        }
        $StagedMsvcp = Join-Path $PackageDir 'msvcp140.dll'
        $Info = (Get-Item -LiteralPath $StagedMsvcp).VersionInfo
        $VcVersion = [version]('{0}.{1}.{2}.{3}' -f $Info.FileMajorPart, $Info.FileMinorPart, $Info.FileBuildPart, $Info.FilePrivatePart)
        if ($VcVersion -lt $MinimumVcRuntime) {
            throw "Visual C++ runtime $VcVersion in $VcRuntimeDir is older than required $MinimumVcRuntime"
        }
    }

    # Verify the staged package passes self-check before writing BUNDLE-MANIFEST.txt.
    & (Join-Path $PackageDir 'pride-runner.exe') self-check --manifest (Join-Path $PackageDir 'app.toml')
    if ($LASTEXITCODE -ne 0) { throw "Staged bundle failed self-check" }

    $Commit = (git rev-parse HEAD 2>$null)
    $Root = (Resolve-Path -LiteralPath $StageDir).Path
    $RootWithSep = $Root.TrimEnd('\', '/') + [IO.Path]::DirectorySeparatorChar
    $PackageDirResolved = (Resolve-Path -LiteralPath $PackageDir).Path

    $AllStagedItems = @(Get-ChildItem -LiteralPath $Root -Recurse -Force)
    foreach ($Item in $AllStagedItems) {
        if (($Item.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
            throw "Symbolic link or junction refused inside staged bundle: $($Item.FullName)"
        }
    }

    $SeenVcHashes = @{}
    $Lines = @(
        "Neurodesk PRIDE bundle: $App"
        "Commit: $Commit"
        ''
        'SHA-256  path'
    )
    $Lines += $AllStagedItems |
        Where-Object { -not $_.PSIsContainer } |
        Sort-Object FullName |
        ForEach-Object {
            $FileHash = (Get-FileHash -LiteralPath $_.FullName -Algorithm SHA256).Hash.ToUpperInvariant()
            if ($VcRuntimeDirFull -and $_.DirectoryName -ieq $PackageDirResolved) {
                $Key = $_.Name.ToLowerInvariant()
                if ($PinnedVcHashes.ContainsKey($Key)) {
                    if ($_.Name -ieq $VcNoticeName -and $_.Length -eq 0) {
                        throw "Staged VC++ redistributable notice file became empty before publication"
                    }
                    if ($FileHash -ne $PinnedVcHashes[$Key]) {
                        throw "Staged VC++ runtime file $($_.Name) changed after verification"
                    }
                    $SeenVcHashes[$Key] = $FileHash
                }
            }
            '{0}  {1}' -f $FileHash, $_.FullName.Substring($RootWithSep.Length)
        }

    if ($VcRuntimeDirFull) {
        foreach ($Name in $ExpectedVcFiles) {
            $Key = $Name.ToLowerInvariant()
            if (-not $SeenVcHashes.ContainsKey($Key)) {
                throw "Pinned VC++ runtime file '$Name' is missing from staged bundle before publication"
            }
        }
    }

    Set-Content -LiteralPath (Join-Path $StageDir 'BUNDLE-MANIFEST.txt') -Value $Lines -Encoding UTF8

    # Publish atomically with rollback: enforce overwrite authorization at publication time and
    # preserve any existing output directory if replacing it fails.
    $BackedUp = $false
    if (Test-Path -LiteralPath $OutDirFull) {
        if (-not $Force) {
            $ExistingAtPublish = @(Get-ChildItem -LiteralPath $OutDirFull -Force)
            if ($ExistingAtPublish.Count -gt 0) {
                throw "Output directory '$OutDir' is not empty; pass -Force to replace it"
            }
        }
        Move-Item -LiteralPath $OutDirFull -Destination $BackupDir
        $BackedUp = $true
    }
    try {
        Move-Item -LiteralPath $StageDir -Destination $OutDirFull
    }
    catch {
        if ($BackedUp -and (Test-Path -LiteralPath $BackupDir) -and -not (Test-Path -LiteralPath $OutDirFull)) {
            Move-Item -LiteralPath $BackupDir -Destination $OutDirFull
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

if ($ZipFull) {
    if (Test-Path -LiteralPath $ZipFull) {
        if (-not $Force) {
            throw "Zip archive '$Zip' already exists; pass -Force to overwrite it"
        }
        Remove-Item -LiteralPath $ZipFull -Force
    }
    $ZipInputs = @(Get-ChildItem -LiteralPath $OutDirFull -Force | ForEach-Object { $_.FullName })
    Compress-Archive -LiteralPath $ZipInputs -DestinationPath $ZipFull
}
Write-Host "Bundle written to $OutDir"
