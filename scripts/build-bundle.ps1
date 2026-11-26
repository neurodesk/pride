param(
    [Parameter(Mandatory = $true)]
    [ValidateSet('probe', 'qsmxt', 'synthseg', 'qiba-msk')]
    [string]$App,
    [string]$OutDir = "dist\neurodesk-pride-$App",
    [string]$RunnerExe = "target\release\pride-runner.exe",
    [string]$VcRuntimeDir,
    [string]$Zip
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

if (-not (Test-Path $RunnerExe)) {
    throw "Runner executable not found: $RunnerExe (run: cargo build --release --locked)"
}

$AppDir = Join-Path 'apps' $App
$ManifestPath = Join-Path $AppDir 'app.toml'
if (-not (Test-Path $ManifestPath)) {
    throw "App manifest not found: $ManifestPath"
}

$XmlFiles = @(Get-ChildItem $AppDir -Filter '*.xml')
if ($XmlFiles.Count -ne 1) {
    throw "Expected exactly one PRIDE XML file in $AppDir; found $($XmlFiles.Count)"
}

& $RunnerExe validate-manifest --manifest $ManifestPath
if ($LASTEXITCODE -ne 0) { throw "Manifest validation failed for $ManifestPath" }
& $RunnerExe check-xml --manifest $ManifestPath --xml $XmlFiles[0].FullName
if ($LASTEXITCODE -ne 0) { throw "PRIDE XML is out of sync with $ManifestPath" }

# Parse install_dir from app.toml.
$InstallDirMatch = Select-String -Path $ManifestPath -Pattern '^\s*install_dir\s*=\s*"([^"]+)"' | Select-Object -First 1
if (-not $InstallDirMatch) { throw "Could not find install_dir in $ManifestPath" }
$InstallDirName = $InstallDirMatch.Matches[0].Groups[1].Value

if (Test-Path $OutDir) { Remove-Item $OutDir -Recurse -Force }
$PackageDir = Join-Path $OutDir $InstallDirName
$ConfigDir  = Join-Path $OutDir 'packageconfiguration'
New-Item -ItemType Directory -Force $PackageDir, $ConfigDir | Out-Null

Copy-Item 'perl\pride-launch.pl' $PackageDir
Copy-Item $ManifestPath (Join-Path $PackageDir 'app.toml')
Copy-Item $RunnerExe (Join-Path $PackageDir 'pride-runner.exe')
Copy-Item 'LICENSE' (Join-Path $PackageDir 'neurodesk-pride.LICENSE')
Copy-Item $XmlFiles[0].FullName $ConfigDir

# Optional app-local Visual C++ 2015-2022 redistributable DLLs (required when bundling ONNX Runtime >= 1.29).
if ($VcRuntimeDir) {
    $MinimumVcRuntime = [version]'14.40.0.0'
    $VcDlls = @(
        'msvcp140.dll', 'msvcp140_1.dll', 'msvcp140_2.dll',
        'msvcp140_atomic_wait.dll', 'msvcp140_codecvt_ids.dll',
        'vcruntime140.dll', 'vcruntime140_1.dll', 'concrt140.dll'
    )
    $Msvcp = Join-Path $VcRuntimeDir 'msvcp140.dll'
    if (-not (Test-Path $Msvcp)) { throw "msvcp140.dll not found in $VcRuntimeDir" }
    $Info = (Get-Item $Msvcp).VersionInfo
    $VcVersion = [version]('{0}.{1}.{2}.{3}' -f $Info.FileMajorPart, $Info.FileMinorPart, $Info.FileBuildPart, $Info.FilePrivatePart)
    if ($VcVersion -lt $MinimumVcRuntime) {
        throw "Visual C++ runtime $VcVersion in $VcRuntimeDir is older than required $MinimumVcRuntime"
    }
    foreach ($dll in $VcDlls) {
        Copy-Item (Join-Path $VcRuntimeDir $dll) $PackageDir
    }
}

$Commit = (git rev-parse HEAD 2>$null)
$Root = (Resolve-Path $OutDir).Path
$Lines = @(
    "Neurodesk PRIDE bundle: $App"
    "Commit: $Commit"
    ''
    'SHA-256  path'
)
$Lines += Get-ChildItem $Root -Recurse -File -Force |
    Sort-Object FullName |
    ForEach-Object {
        '{0}  {1}' -f (Get-FileHash $_.FullName -Algorithm SHA256).Hash, $_.FullName.Substring($Root.Length + 1)
    }
Set-Content -Path (Join-Path $OutDir 'BUNDLE-MANIFEST.txt') -Value $Lines -Encoding UTF8

if ($Zip) {
    if (Test-Path $Zip) { Remove-Item $Zip }
    Compress-Archive -Path (Join-Path $OutDir '*') -DestinationPath $Zip
}
Write-Host "Bundle written to $OutDir"
