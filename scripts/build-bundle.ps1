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

if (-not (Test-Path -LiteralPath $RunnerExe)) {
    throw "Runner executable not found: $RunnerExe (run: cargo build --release --locked)"
}

$AppDir = Join-Path 'apps' $App
$ManifestPath = Join-Path $AppDir 'app.toml'
if (-not (Test-Path -LiteralPath $ManifestPath)) {
    throw "App manifest not found: $ManifestPath"
}

$XmlFiles = @(Get-ChildItem -LiteralPath $AppDir -Filter '*.xml')
if ($XmlFiles.Count -ne 1) {
    throw "Expected exactly one PRIDE XML file in $AppDir; found $($XmlFiles.Count)"
}

& $RunnerExe validate-manifest --manifest $ManifestPath
if ($LASTEXITCODE -ne 0) { throw "Manifest validation failed for $ManifestPath" }
& $RunnerExe check-xml --manifest $ManifestPath --xml $XmlFiles[0].FullName
if ($LASTEXITCODE -ne 0) { throw "PRIDE XML is out of sync with $ManifestPath" }

$InstallDirMatch = Select-String -LiteralPath $ManifestPath -Pattern '^\s*install_dir\s*=\s*"([^"]+)"' | Select-Object -First 1
if (-not $InstallDirMatch) { throw "Could not find install_dir in $ManifestPath" }
$InstallDirName = $InstallDirMatch.Matches[0].Groups[1].Value

if (Test-Path -LiteralPath $OutDir) {
    $Existing = @(Get-ChildItem -LiteralPath $OutDir -Force)
    if ($Existing.Count -gt 0 -and -not $Force) {
        throw "Output directory '$OutDir' is not empty; pass -Force to replace it"
    }
    Remove-Item -LiteralPath $OutDir -Recurse -Force
}

$PackageDir = Join-Path $OutDir $InstallDirName
$ConfigDir  = Join-Path $OutDir 'packageconfiguration'
New-Item -ItemType Directory -Force $PackageDir, $ConfigDir | Out-Null

Copy-Item -LiteralPath 'perl\pride-launch.pl' -Destination $PackageDir
Copy-Item -LiteralPath $ManifestPath -Destination (Join-Path $PackageDir 'app.toml')
Copy-Item -LiteralPath $RunnerExe -Destination (Join-Path $PackageDir 'pride-runner.exe')
Copy-Item -LiteralPath 'LICENSE' -Destination (Join-Path $PackageDir 'neurodesk-pride.LICENSE')
if (-not (Test-Path -LiteralPath 'THIRD_PARTY_NOTICES.txt')) {
    throw "Required third-party notices file not found: THIRD_PARTY_NOTICES.txt"
}
Copy-Item -LiteralPath 'THIRD_PARTY_NOTICES.txt' -Destination (Join-Path $PackageDir 'THIRD_PARTY_NOTICES.txt')
Copy-Item -LiteralPath $XmlFiles[0].FullName -Destination $ConfigDir

if ($VcRuntimeDir) {
    if ([string]::IsNullOrWhiteSpace($VcRuntimeChecksums)) {
        throw "-VcRuntimeChecksums (pinned SHA-256 manifest covering all 8 VC++ runtime DLLs and VC_REDIST_NOTICE.txt) is required when -VcRuntimeDir is set"
    }
    if (-not (Test-Path -LiteralPath $VcRuntimeChecksums -PathType Leaf)) {
        throw "VC++ runtime checksum manifest not found: $VcRuntimeChecksums"
    }
    $VcChecksumsItem = Get-Item -LiteralPath $VcRuntimeChecksums -Force
    if (($VcChecksumsItem.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
        throw "VC++ runtime checksum manifest must not be a symbolic link or junction: $VcRuntimeChecksums"
    }
    $VcDirItem = Get-Item -LiteralPath $VcRuntimeDir -Force
    if (($VcDirItem.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
        throw "VC++ runtime directory must not be a symbolic link or junction: $VcRuntimeDir"
    }
    $MinimumVcRuntime = [version]'14.40.0.0'
    $VcDlls = @(
        'msvcp140.dll', 'msvcp140_1.dll', 'msvcp140_2.dll',
        'msvcp140_atomic_wait.dll', 'msvcp140_codecvt_ids.dll',
        'vcruntime140.dll', 'vcruntime140_1.dll', 'concrt140.dll'
    )
    $VcNoticeName = 'VC_REDIST_NOTICE.txt'
    $ExpectedVcFiles = @($VcDlls + $VcNoticeName)
    $ExpectedSet = @{}
    foreach ($Name in $ExpectedVcFiles) { $ExpectedSet[$Name.ToLowerInvariant()] = $Name }

    $PinnedHashes = @{}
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
        if ($PinnedHashes.ContainsKey($Key)) {
            throw "Duplicate entry '$FileName' in VC++ runtime checksum manifest $VcRuntimeChecksums"
        }
        $PinnedHashes[$Key] = $Hash
    }
    foreach ($Name in $ExpectedVcFiles) {
        if (-not $PinnedHashes.ContainsKey($Name.ToLowerInvariant())) {
            throw "Missing pinned SHA-256 entry for '$Name' in $VcRuntimeChecksums"
        }
    }

    $Msvcp = Join-Path $VcRuntimeDir 'msvcp140.dll'
    if (-not (Test-Path -LiteralPath $Msvcp -PathType Leaf)) { throw "msvcp140.dll not found in $VcRuntimeDir" }
    $Info = (Get-Item -LiteralPath $Msvcp).VersionInfo
    $VcVersion = [version]('{0}.{1}.{2}.{3}' -f $Info.FileMajorPart, $Info.FileMinorPart, $Info.FileBuildPart, $Info.FilePrivatePart)
    if ($VcVersion -lt $MinimumVcRuntime) {
        throw "Visual C++ runtime $VcVersion in $VcRuntimeDir is older than required $MinimumVcRuntime"
    }
    foreach ($FileName in $ExpectedVcFiles) {
        $SrcPath = Join-Path $VcRuntimeDir $FileName
        if (-not (Test-Path -LiteralPath $SrcPath -PathType Leaf)) {
            throw "Required VC++ runtime file not found: $SrcPath"
        }
        $FileItem = Get-Item -LiteralPath $SrcPath -Force
        if (($FileItem.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
            throw "Symbolic link or junction refused in VC++ runtime directory: $SrcPath"
        }
        if ($FileName -ieq $VcNoticeName -and $FileItem.Length -eq 0) {
            throw "VC++ redistributable notice file must not be empty: $SrcPath"
        }
        $ActualHash = (Get-FileHash -LiteralPath $SrcPath -Algorithm SHA256).Hash.ToUpperInvariant()
        $ExpectedHash = $PinnedHashes[$FileName.ToLowerInvariant()]
        if ($ActualHash -ne $ExpectedHash) {
            throw "SHA-256 mismatch for VC++ runtime input ${FileName}: expected $ExpectedHash, got $ActualHash"
        }
        Copy-Item -LiteralPath $SrcPath -Destination (Join-Path $PackageDir $FileName)
    }
}

# Verify the staged package passes self-check before writing BUNDLE-MANIFEST.txt.
& (Join-Path $PackageDir 'pride-runner.exe') self-check --manifest (Join-Path $PackageDir 'app.toml')
if ($LASTEXITCODE -ne 0) { throw "Staged bundle failed self-check" }

$Commit = (git rev-parse HEAD 2>$null)
$Root = (Resolve-Path -LiteralPath $OutDir).Path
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
        '{0}  {1}' -f (Get-FileHash -LiteralPath $_.FullName -Algorithm SHA256).Hash, $_.FullName.Substring($RootWithSep.Length)
    }
Set-Content -LiteralPath (Join-Path $OutDir 'BUNDLE-MANIFEST.txt') -Value $Lines -Encoding UTF8

if ($Zip) {
    if (Test-Path -LiteralPath $Zip) {
        if (-not $Force) {
            throw "Zip archive '$Zip' already exists; pass -Force to overwrite it"
        }
        Remove-Item -LiteralPath $Zip -Force
    }
    $ZipInputs = @(Get-ChildItem -LiteralPath $OutDir -Force | ForEach-Object { $_.FullName })
    Compress-Archive -LiteralPath $ZipInputs -DestinationPath $Zip
}
Write-Host "Bundle written to $OutDir"
