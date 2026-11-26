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

function Assert-NoReparsePointInPath([string]$PathToCheck, [string]$Label) {
    $FullPath = [IO.Path]::GetFullPath($PathToCheck)
    $Root = [IO.Path]::GetPathRoot($FullPath)
    if ([string]::IsNullOrEmpty($Root)) {
        throw "Could not determine root for ${Label}: $PathToCheck"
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

if (-not (Test-Path -LiteralPath $RunnerExe -PathType Leaf)) {
    throw "Runner executable not found: $RunnerExe (run: cargo build --release --locked)"
}

$AppDir = Join-Path 'apps' $App
$ManifestPath = Join-Path $AppDir 'app.toml'
if (-not (Test-Path -LiteralPath $ManifestPath -PathType Leaf)) {
    throw "App manifest not found: $ManifestPath"
}

$XmlFiles = @(Get-ChildItem -LiteralPath $AppDir -Filter '*.xml')
if ($XmlFiles.Count -ne 1) {
    throw "Expected exactly one PRIDE XML file in $AppDir; found $($XmlFiles.Count)"
}

if (-not (Test-Path -LiteralPath 'THIRD_PARTY_NOTICES.txt' -PathType Leaf)) {
    throw "Required third-party notices file not found: THIRD_PARTY_NOTICES.txt"
}

if ((Test-Path -LiteralPath $OutDir) -and -not $Force) {
    $Existing = @(Get-ChildItem -LiteralPath $OutDir -Force)
    if ($Existing.Count -gt 0) {
        throw "Output directory '$OutDir' is not empty; pass -Force to replace it"
    }
}
if ($Zip -and (Test-Path -LiteralPath $Zip) -and -not $Force) {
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

if ($VcRuntimeChecksums -and [string]::IsNullOrWhiteSpace($VcRuntimeDir)) {
    throw "-VcRuntimeChecksums requires -VcRuntimeDir"
}

if ($VcRuntimeDir) {
    if ([string]::IsNullOrWhiteSpace($VcRuntimeChecksums)) {
        throw "-VcRuntimeChecksums (pinned SHA-256 manifest covering all 8 VC++ runtime DLLs and VC_REDIST_NOTICE.txt) is required when -VcRuntimeDir is set"
    }
    if (-not (Test-Path -LiteralPath $VcRuntimeDir -PathType Container)) {
        throw "VC++ runtime directory not found: $VcRuntimeDir"
    }
    if (-not (Test-Path -LiteralPath $VcRuntimeChecksums -PathType Leaf)) {
        throw "VC++ runtime checksum manifest not found: $VcRuntimeChecksums"
    }
    Assert-NoReparsePointInPath $VcRuntimeDir 'VC++ runtime directory'
    Assert-NoReparsePointInPath $VcRuntimeChecksums 'VC++ runtime checksum manifest'

    $ExpectedSet = @{}
    foreach ($Name in $ExpectedVcFiles) { $ExpectedSet[$Name.ToLowerInvariant()] = $Name }

    foreach ($Line in Get-Content -LiteralPath $VcRuntimeChecksums) {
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
        $SrcPath = Join-Path $VcRuntimeDir $FileName
        if (-not (Test-Path -LiteralPath $SrcPath -PathType Leaf)) {
            throw "Required VC++ runtime file not found: $SrcPath"
        }
        Assert-NoReparsePointInPath $SrcPath "VC++ runtime input $FileName"
    }
}

& $RunnerExe validate-manifest --manifest $ManifestPath
if ($LASTEXITCODE -ne 0) { throw "Manifest validation failed for $ManifestPath" }
& $RunnerExe check-xml --manifest $ManifestPath --xml $XmlFiles[0].FullName
if ($LASTEXITCODE -ne 0) { throw "PRIDE XML is out of sync with $ManifestPath" }

$InstallDirMatch = Select-String -LiteralPath $ManifestPath -Pattern '^\s*install_dir\s*=\s*"([^"]+)"' | Select-Object -First 1
if (-not $InstallDirMatch) { throw "Could not find install_dir in $ManifestPath" }
$InstallDirName = $InstallDirMatch.Matches[0].Groups[1].Value

# Build and verify everything inside a private staging directory before touching $OutDir.
$OutDirFull = [IO.Path]::GetFullPath($OutDir)
$OutParent = Split-Path -Parent $OutDirFull
if ([string]::IsNullOrEmpty($OutParent)) { $OutParent = (Get-Location).Path }
New-Item -ItemType Directory -Force $OutParent | Out-Null
$StageDir = Join-Path $OutParent ('.stage-' + [Guid]::NewGuid().ToString('N'))

try {
    $PackageDir = Join-Path $StageDir $InstallDirName
    $ConfigDir  = Join-Path $StageDir 'packageconfiguration'
    New-Item -ItemType Directory -Force $PackageDir, $ConfigDir | Out-Null

    Copy-Item -LiteralPath (Join-Path 'perl' 'pride-launch.pl') -Destination $PackageDir
    Copy-Item -LiteralPath $ManifestPath -Destination (Join-Path $PackageDir 'app.toml')
    Copy-Item -LiteralPath $RunnerExe -Destination (Join-Path $PackageDir 'pride-runner.exe')
    Copy-Item -LiteralPath 'LICENSE' -Destination (Join-Path $PackageDir 'neurodesk-pride.LICENSE')
    Copy-Item -LiteralPath 'THIRD_PARTY_NOTICES.txt' -Destination (Join-Path $PackageDir 'THIRD_PARTY_NOTICES.txt')
    Copy-Item -LiteralPath $XmlFiles[0].FullName -Destination $ConfigDir

    if ($VcRuntimeDir) {
        # Copy first, then verify the staged bytes (size, version, and SHA-256) against the
        # pinned checksums so a concurrent modification in $VcRuntimeDir cannot enter the bundle.
        foreach ($FileName in $ExpectedVcFiles) {
            $SrcPath = Join-Path $VcRuntimeDir $FileName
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
    $Lines = @(
        "Neurodesk PRIDE bundle: $App"
        "Commit: $Commit"
        ''
        'SHA-256  path'
    )
    $Lines += Get-ChildItem -LiteralPath $Root -Recurse -File -Force |
        Sort-Object FullName |
        ForEach-Object {
            $FileHash = (Get-FileHash -LiteralPath $_.FullName -Algorithm SHA256).Hash.ToUpperInvariant()
            if ($VcRuntimeDir -and $_.DirectoryName -ieq $PackageDir) {
                $Key = $_.Name.ToLowerInvariant()
                if ($PinnedVcHashes.ContainsKey($Key) -and $FileHash -ne $PinnedVcHashes[$Key]) {
                    throw "Staged VC++ runtime file $($_.Name) changed after verification"
                }
            }
            '{0}  {1}' -f $FileHash, $_.FullName.Substring($RootWithSep.Length)
        }
    Set-Content -LiteralPath (Join-Path $StageDir 'BUNDLE-MANIFEST.txt') -Value $Lines -Encoding UTF8

    if (Test-Path -LiteralPath $OutDirFull) {
        Remove-Item -LiteralPath $OutDirFull -Recurse -Force
    }
    Move-Item -LiteralPath $StageDir -Destination $OutDirFull
}
finally {
    if (Test-Path -LiteralPath $StageDir) {
        Remove-Item -LiteralPath $StageDir -Recurse -Force
    }
}

if ($Zip) {
    if (Test-Path -LiteralPath $Zip) {
        Remove-Item -LiteralPath $Zip -Force
    }
    $ZipInputs = @(Get-ChildItem -LiteralPath $OutDirFull -Force | ForEach-Object { $_.FullName })
    Compress-Archive -LiteralPath $ZipInputs -DestinationPath $Zip
}
Write-Host "Bundle written to $OutDir"
