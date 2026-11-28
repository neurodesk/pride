<#
.SYNOPSIS
Verify offline Windows bundles inside a clean Windows Server Core container (standing in for a
Philips PRIDE scanner host with no VC++ runtime or with Visual C++ 2015-2019 14.29).

.DESCRIPTION
- For `-App synthseg` and `-App flames`:
  1. Negative control: copies the bundled webapp tree, removes the 8 app-local VC++ 14.40+ DLLs
     next to `onnxruntime_binding.node`, and asserts `<app>.exe self-check` fails with
     `ERR_DLOPEN_FAILED`.
  2. Positive bundle check: runs `pride-runner.exe self-check --manifest app.toml`, verifies
     bundled `dcm2niix.exe -v`, and executes real inference on a synthetic 32x32x32 NIfTI-1 phantom.
- For `-App synthsr`:
  1. Negative control: copies the bundled `synthsr\` tree, removes the 8 app-local VC++ 14.40+ DLLs,
     and asserts `synthsr.exe --self-check` fails due to missing VC++ runtime DLLs / entry points.
  2. Positive bundle check: runs `pride-runner.exe self-check --manifest app.toml`, verifies
     bundled `dcm2niix.exe -v`, and executes real CPU inference on a synthetic 32x32x32 NIfTI-1 phantom.
- For `-App n4`:
  Runs `pride-runner.exe self-check --manifest app.toml`, verifies bundled `dcm2niix.exe -v`, and
  executes real N4 bias correction on a synthetic 32x32x32 NIfTI-1 phantom (`input_desc-n4.nii.gz`).
- For `-App qsmxt`:
  Runs the DLL-removal negative control (on `none`), `pride-runner.exe self-check --manifest app.toml`,
  `dcm2niix.exe -v`, and `qsmxt.exe` subcommand CLI contract checks.
#>
param(
    [ValidateSet('synthseg', 'qsmxt', 'synthsr', 'flames', 'n4')]
    [string]$App = 'synthseg',
    [ValidateSet('none', 'vc2019')]
    [string]$SystemRuntime = 'none',
    [string]$Bundle = 'C:\e2e\bundle',
    [switch]$SkipRamCheck
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

function Write-SyntheticNifti32Gz([string]$DestinationPath) {
    # Build a valid gzipped 32x32x32 float32 NIfTI-1 volume (`input.nii.gz`, matching production
    # `dcm2niix -z i -f input`) with 1 mm RAS sform so real webapp CLIs execute end-to-end.
    $N = 32
    $Header = New-Object byte[] 352
    [Array]::Copy([BitConverter]::GetBytes([int]348), 0, $Header, 0, 4)          # sizeof_hdr
    [Array]::Copy([BitConverter]::GetBytes([int16]3), 0, $Header, 40, 2)         # dim[0]=3
    [Array]::Copy([BitConverter]::GetBytes([int16]$N), 0, $Header, 42, 2)        # dim[1]=32
    [Array]::Copy([BitConverter]::GetBytes([int16]$N), 0, $Header, 44, 2)        # dim[2]=32
    [Array]::Copy([BitConverter]::GetBytes([int16]$N), 0, $Header, 46, 2)        # dim[3]=32
    [Array]::Copy([BitConverter]::GetBytes([int16]16), 0, $Header, 70, 2)        # datatype=FLOAT32
    [Array]::Copy([BitConverter]::GetBytes([int16]32), 0, $Header, 72, 2)        # bitpix=32
    [Array]::Copy([BitConverter]::GetBytes([single]1.0), 0, $Header, 76, 4)      # pixdim[0]=1
    [Array]::Copy([BitConverter]::GetBytes([single]1.0), 0, $Header, 80, 4)      # pixdim[1]=1 mm
    [Array]::Copy([BitConverter]::GetBytes([single]1.0), 0, $Header, 84, 4)      # pixdim[2]=1 mm
    [Array]::Copy([BitConverter]::GetBytes([single]1.0), 0, $Header, 88, 4)      # pixdim[3]=1 mm
    [Array]::Copy([BitConverter]::GetBytes([single]352.0), 0, $Header, 108, 4)   # vox_offset=352
    [Array]::Copy([BitConverter]::GetBytes([single]1.0), 0, $Header, 112, 4)     # scl_slope=1
    $Header[123] = 2                                                             # xyzt_units=mm
    [Array]::Copy([BitConverter]::GetBytes([int16]1), 0, $Header, 254, 2)        # sform_code=1
    [Array]::Copy([BitConverter]::GetBytes([single]1.0), 0, $Header, 280, 4)     # srow_x[0]=1
    [Array]::Copy([BitConverter]::GetBytes([single]1.0), 0, $Header, 300, 4)     # srow_y[1]=1
    [Array]::Copy([BitConverter]::GetBytes([single]1.0), 0, $Header, 320, 4)     # srow_z[2]=1
    [Array]::Copy([Text.Encoding]::ASCII.GetBytes("n+1`0"), 0, $Header, 344, 4)  # magic="n+1\0"

    $VoxelCount = $N * $N * $N
    $VoxelBytes = New-Object byte[] ($VoxelCount * 4)
    $Idx = 0
    for ($z = 0; $z -lt $N; $z++) {
        $dz = $z - 15.5
        for ($y = 0; $y -lt $N; $y++) {
            $dy = $y - 15.5
            for ($x = 0; $x -lt $N; $x++) {
                $dx = $x - 15.5
                $r2 = $dx * $dx + $dy * $dy + $dz * $dz
                $val = if ($r2 -lt 100.0) { [single]500.0 } elseif ($r2 -lt 196.0) { [single]250.0 } else { [single]0.0 }
                [Array]::Copy([BitConverter]::GetBytes($val), 0, $VoxelBytes, $Idx, 4)
                $Idx += 4
            }
        }
    }
    $FileStream = [IO.File]::Create($DestinationPath)
    try {
        $GzipStream = New-Object System.IO.Compression.GZipStream($FileStream, [System.IO.Compression.CompressionLevel]::Optimal)
        try {
            $GzipStream.Write($Header, 0, $Header.Length)
            $GzipStream.Write($VoxelBytes, 0, $VoxelBytes.Length)
        }
        finally {
            $GzipStream.Dispose()
        }
    }
    finally {
        $FileStream.Dispose()
    }
}

function Remove-VcRuntimeDlls([string]$DirectoryPath) {
    Get-ChildItem -LiteralPath $DirectoryPath -File |
        Where-Object {
            $_.Name -like 'msvcp140*.dll' -or $_.Name -like 'vcruntime140*.dll' -or $_.Name -ieq 'concrt140.dll'
        } |
        Remove-Item -Force
}

if ($SystemRuntime -eq 'vc2019') {
    $installer = Start-Process 'C:\e2e\vc_redist_2019.x64.exe' `
        -ArgumentList '/install', '/quiet', '/norestart' -Wait -PassThru
    if ($installer.ExitCode -notin 0, 3010) {
        throw "Visual C++ 2019 runtime install failed with exit code $($installer.ExitCode)"
    }
}

$SystemMsvcp = 'C:\Windows\System32\msvcp140.dll'
if (Test-Path -LiteralPath $SystemMsvcp) {
    "System Visual C++ runtime: msvcp140.dll $((Get-Item -LiteralPath $SystemMsvcp).VersionInfo.FileVersion)"
} else {
    'System Visual C++ runtime: none'
}
"Windows: $([Environment]::OSVersion.VersionString)"

$PackageDirMap = @{
    'synthseg' = 'inlineSynthSegPride'
    'synthsr'  = 'inlineSynthSRPride'
    'flames'   = 'inlineFLAMeSPride'
    'n4'       = 'inlineN4Pride'
    'qsmxt'    = 'inlineQSMxTPride'
}
$PackageDir = Join-Path $Bundle $PackageDirMap[$App]
$OrtBindingRel = 'app\node_modules\onnxruntime-node\bin\napi-v6\win32\x64'

if ($App -eq 'synthseg' -or $App -eq 'flames') {
    $AppSubDir = Join-Path $PackageDir $App
    $ExeName = "$App.exe"
    "--- Negative control: $App without the bundle app-local Visual C++ DLLs"
    $ControlDir = "C:\control\$App"
    if (Test-Path -LiteralPath $ControlDir) {
        Remove-Item -LiteralPath $ControlDir -Recurse -Force
    }
    New-Item -ItemType Directory -Force (Split-Path -Parent $ControlDir) | Out-Null
    Copy-Item -LiteralPath $AppSubDir -Destination $ControlDir -Recurse
    Remove-VcRuntimeDlls (Join-Path $ControlDir $OrtBindingRel)

    $ErrorActionPreference = 'Continue'
    $NegOutput = & (Join-Path $ControlDir $ExeName) self-check 2>&1 | Out-String
    $NegExit = $LASTEXITCODE
    $ErrorActionPreference = 'Stop'
    ($NegOutput -split "`n" | Select-Object -First 8) -join "`n"
    if ($NegExit -eq 0) {
        throw "Negative control unexpectedly passed for ${App}: container already provides a compatible VC++ runtime"
    }
    if ($NegOutput -notmatch 'ERR_DLOPEN_FAILED') {
        throw "Negative control failed for $App for an unexpected reason (exit $NegExit)"
    }
    "Negative control failed as expected with ERR_DLOPEN_FAILED (exit $NegExit)"
}
elseif ($App -eq 'synthsr') {
    # Fail loudly if the container OS image lacks dxgi.dll so a missing DirectX DLL cannot
    # masquerade as a passing VC++ DLL-removal negative control.
    if (-not (Test-Path -LiteralPath 'C:\Windows\System32\dxgi.dll' -PathType Leaf)) {
        throw 'Container image lacks C:\Windows\System32\dxgi.dll required at load time by upstream synthsr.exe; cannot validate VC++ DLL-removal negative control on this image without a CPU-only build'
    }
    $SynthSrDir = Join-Path $PackageDir 'synthsr'
    '--- Negative control: synthsr.exe without the bundle app-local Visual C++ DLLs'
    $ControlDir = 'C:\control\synthsr'
    if (Test-Path -LiteralPath $ControlDir) {
        Remove-Item -LiteralPath $ControlDir -Recurse -Force
    }
    New-Item -ItemType Directory -Force (Split-Path -Parent $ControlDir) | Out-Null
    Copy-Item -LiteralPath $SynthSrDir -Destination $ControlDir -Recurse
    Remove-VcRuntimeDlls $ControlDir

    $ErrorActionPreference = 'Continue'
    $NegOutput = & (Join-Path $ControlDir 'synthsr.exe') --self-check 2>&1 | Out-String
    $NegExit = $LASTEXITCODE
    $ErrorActionPreference = 'Stop'
    $ExpectedCodes = @(-1073741515, -1073741511) # STATUS_DLL_NOT_FOUND, STATUS_ENTRYPOINT_NOT_FOUND
    if ($ExpectedCodes -notcontains $NegExit) {
        throw "SynthSR negative control ($SystemRuntime) expected STATUS_DLL_NOT_FOUND (-1073741515) or STATUS_ENTRYPOINT_NOT_FOUND (-1073741511), got exit $NegExit ($NegOutput)"
    }
    "Negative control failed as expected without app-local VC++ DLLs (exit $NegExit)"
}
elseif ($App -eq 'n4') {
    # n4.exe, runtime/node.exe, and dcm2niix.exe (v1.0.20261029) are statically linked with zero
    # VC++ runtime imports; positive execution in a clean Server Core container proves zero CRT dependency.
    '--- Static/WASM bundle (n4): no VC++ DLL dependency expected; verifying directly on container'
}
elseif ($App -eq 'qsmxt') {
    if ($SystemRuntime -eq 'none') {
        '--- Negative control: qsmxt.exe without app-local Visual C++ DLLs'
        $ControlQsm = 'C:\control\qsmxt'
        if (Test-Path -LiteralPath $ControlQsm) {
            Remove-Item -LiteralPath $ControlQsm -Recurse -Force
        }
        New-Item -ItemType Directory -Force $ControlQsm | Out-Null
        Copy-Item -LiteralPath (Join-Path $PackageDir 'qsmxt.exe') -Destination (Join-Path $ControlQsm 'qsmxt.exe')

        $ErrorActionPreference = 'Continue'
        $null = & (Join-Path $ControlQsm 'qsmxt.exe') --version 2>&1
        $NegExit = $LASTEXITCODE
        $ErrorActionPreference = 'Stop'
        if ($NegExit -ne -1073741515 -and $NegExit -ne 0xC0000135) {
            throw "QSMxT negative control expected STATUS_DLL_NOT_FOUND (-1073741515 / 0xC0000135), got exit $NegExit"
        }
        "Negative control failed as expected with STATUS_DLL_NOT_FOUND (exit $NegExit)"
    }
}

'--- Positive check: pride-runner.exe self-check on unmodified bundle'
$SelfCheckArgs = @('self-check', '--manifest', (Join-Path $PackageDir 'app.toml'))
if ($SkipRamCheck) {
    $SelfCheckArgs += '--skip-ram-check'
}
& (Join-Path $PackageDir 'pride-runner.exe') @SelfCheckArgs
if ($LASTEXITCODE -ne 0) {
    throw "Bundled pride-runner.exe self-check failed with exit code $LASTEXITCODE"
}

'--- Positive check: bundled dcm2niix.exe smoke check'
$Dcm2niixExe = Join-Path $PackageDir 'dcm2niix.exe'
$ErrorActionPreference = 'Continue'
$D2nOut = & $Dcm2niixExe -v 2>&1 | Out-String
$D2nExit = $LASTEXITCODE
$ErrorActionPreference = 'Stop'
# Per rordenlab/dcm2niix ERRORS.md, `dcm2niix -v` exits with code 3 (EXIT_VERSION).
if ($D2nExit -ne 3 -or $D2nOut -notmatch 'dcm2niiX') {
    throw "Bundled dcm2niix.exe smoke check failed (expected exit 3, got $D2nExit): $D2nOut"
}
if ($App -ne 'qsmxt' -and $D2nOut -notmatch 'v1\.0\.20261029') {
    throw "Unexpected dcm2niix.exe version for $App bundle: $D2nOut"
}
"Bundled dcm2niix.exe smoke check passed (exit 3)."

if ($App -in @('synthseg', 'synthsr', 'flames', 'n4')) {
    "--- Positive check: real $App execution on synthetic 32x32x32 NIfTI-1 phantom"
    $SmokeRoot = "C:\e2e\smoke-$App"
    if (Test-Path -LiteralPath $SmokeRoot) {
        Remove-Item -LiteralPath $SmokeRoot -Recurse -Force
    }
    $SmokeOutDir = Join-Path $SmokeRoot 'out'
    New-Item -ItemType Directory -Force $SmokeOutDir | Out-Null
    $SmokeNii = Join-Path $SmokeRoot 'input.nii.gz'
    Write-SyntheticNifti32Gz $SmokeNii

    switch ($App) {
        'synthseg' {
            $ExpectedOut = Join-Path $SmokeOutDir 'input_synthseg.nii.gz'
            & (Join-Path $PackageDir 'synthseg\synthseg.exe') $SmokeNii $SmokeOutDir --no-ct --offline --mode fast
        }
        'synthsr' {
            $ExpectedOut = Join-Path $SmokeOutDir 'input_synthsr.nii.gz'
            & (Join-Path $PackageDir 'synthsr\synthsr.exe') $SmokeNii $ExpectedOut --device cpu
        }
        'flames' {
            $ExpectedOut = Join-Path $SmokeOutDir 'input_lesions.nii'
            & (Join-Path $PackageDir 'flames\flames.exe') $SmokeNii $SmokeOutDir --offline --folds 1
        }
        'n4' {
            $ExpectedOut = Join-Path $SmokeOutDir 'input_desc-n4.nii.gz'
            & (Join-Path $PackageDir 'n4\n4.exe') $SmokeNii $SmokeOutDir
        }
    }
    if ($LASTEXITCODE -ne 0) {
        throw "Real $App smoke execution failed with exit code $LASTEXITCODE"
    }
    if (-not (Test-Path -LiteralPath $ExpectedOut -PathType Leaf) -or (Get-Item -LiteralPath $ExpectedOut).Length -eq 0) {
        throw "Real $App did not emit expected output file $ExpectedOut"
    }
    "Real $App smoke execution produced $ExpectedOut ($((Get-Item -LiteralPath $ExpectedOut).Length) bytes)."
}
else {
    '--- Positive check: real qsmxt.exe subcommand CLI contract smoke checks'
    $QsmxtExe = Join-Path $PackageDir 'qsmxt.exe'
    foreach ($Sub in @('dicom-convert', 'validate', 'run')) {
        $HelpOut = & $QsmxtExe $Sub --help 2>&1 | Out-String
        if ($LASTEXITCODE -ne 0) {
            throw "qsmxt.exe $Sub --help failed with exit code $LASTEXITCODE"
        }
        if ($Sub -eq 'run' -and $HelpOut -notmatch '--config') {
            throw "qsmxt.exe run --help did not document expected --config flag"
        }
    }
    'Real qsmxt.exe subcommand CLI contract checks passed.'
}

"Container bundle verification ($App / $SystemRuntime) passed."
