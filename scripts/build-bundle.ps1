param(
    [Parameter(Mandatory = $true)]
    # Only apps whose runtime assets and adapters are implemented may be packaged.
    [ValidateSet('probe')]
    [string]$App,
    [string]$OutDir = "dist\neurodesk-pride-$App",
    [string]$RunnerExe = "target\release\pride-runner.exe",
    [string]$VcRuntimeDir,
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
    $MinimumVcRuntime = [version]'14.40.0.0'
    $VcDlls = @(
        'msvcp140.dll', 'msvcp140_1.dll', 'msvcp140_2.dll',
        'msvcp140_atomic_wait.dll', 'msvcp140_codecvt_ids.dll',
        'vcruntime140.dll', 'vcruntime140_1.dll', 'concrt140.dll'
    )
    $Msvcp = Join-Path $VcRuntimeDir 'msvcp140.dll'
    if (-not (Test-Path -LiteralPath $Msvcp)) { throw "msvcp140.dll not found in $VcRuntimeDir" }
    $Info = (Get-Item -LiteralPath $Msvcp).VersionInfo
    $VcVersion = [version]('{0}.{1}.{2}.{3}' -f $Info.FileMajorPart, $Info.FileMinorPart, $Info.FileBuildPart, $Info.FilePrivatePart)
    if ($VcVersion -lt $MinimumVcRuntime) {
        throw "Visual C++ runtime $VcVersion in $VcRuntimeDir is older than required $MinimumVcRuntime"
    }
    foreach ($dll in $VcDlls) {
        Copy-Item -LiteralPath (Join-Path $VcRuntimeDir $dll) -Destination $PackageDir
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
