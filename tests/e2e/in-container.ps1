<#
.SYNOPSIS
Verify offline Windows bundles inside a clean Windows Server Core container (standing in for a
Philips PRIDE scanner host with no VC++ runtime or with Visual C++ 2015-2019 14.29).

.DESCRIPTION
- For `-App synthseg`:
  1. Negative control: copies the bundled `synthseg\` tree, removes the 8 app-local VC++ 14.40+ DLLs
     next to `onnxruntime_binding.node`, and asserts `synthseg.exe self-check` fails with
     `ERR_DLOPEN_FAILED`.
  2. Positive bundle check: runs `pride-runner.exe self-check --manifest app.toml` on the unmodified
     bundle (with optional `--skip-ram-check` on memory-constrained CI runners) and verifies bundled
     `dcm2niix.exe -h` executes cleanly without missing system DLLs.
- For `-App qsmxt`:
  Runs `pride-runner.exe self-check --manifest app.toml` (which invokes `qsmxt.exe --version` and
  checks every pinned asset hash) and verifies bundled `dcm2niix.exe -h` executes cleanly inside a
  clean Windows Server Core container with no Visual C++ runtime installed.
#>
param(
    [ValidateSet('synthseg', 'qsmxt')]
    [string]$App = 'synthseg',
    [ValidateSet('none', 'vc2019')]
    [string]$SystemRuntime = 'none',
    [string]$Bundle = 'C:\e2e\bundle',
    [switch]$SkipRamCheck
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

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

if ($App -eq 'synthseg') {
    $PackageDir = Join-Path $Bundle 'inlineSynthSegPride'
    $SynthSegDir = Join-Path $PackageDir 'synthseg'
    $BindingRel = 'app\node_modules\onnxruntime-node\bin\napi-v6\win32\x64'

    '--- Negative control: SynthSeg without the bundle app-local Visual C++ DLLs'
    $ControlDir = 'C:\control\synthseg'
    if (Test-Path -LiteralPath $ControlDir) {
        Remove-Item -LiteralPath $ControlDir -Recurse -Force
    }
    New-Item -ItemType Directory -Force (Split-Path -Parent $ControlDir) | Out-Null
    Copy-Item -LiteralPath $SynthSegDir -Destination $ControlDir -Recurse
    $ControlBinding = Join-Path $ControlDir $BindingRel
    Get-ChildItem -LiteralPath $ControlBinding -File |
        Where-Object {
            $_.Name -like 'msvcp140*.dll' -or $_.Name -like 'vcruntime140*.dll' -or $_.Name -ieq 'concrt140.dll'
        } |
        Remove-Item -Force

    $ErrorActionPreference = 'Continue'
    $NegOutput = & (Join-Path $ControlDir 'synthseg.exe') self-check 2>&1 | Out-String
    $NegExit = $LASTEXITCODE
    $ErrorActionPreference = 'Stop'
    ($NegOutput -split "`n" | Select-Object -First 8) -join "`n"
    if ($NegExit -eq 0) {
        throw 'Negative control unexpectedly passed: container already provides a compatible VC++ runtime'
    }
    if ($NegOutput -notmatch 'ERR_DLOPEN_FAILED') {
        throw "Negative control failed for an unexpected reason (exit $NegExit)"
    }
    "Negative control failed as expected with ERR_DLOPEN_FAILED (exit $NegExit)"
}
else {
    $PackageDir = Join-Path $Bundle 'inlineQSMxTPride'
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
if ($App -eq 'synthseg' -and $D2nOut -notmatch 'v1\.0\.20261029') {
    throw "Unexpected dcm2niix.exe version for synthseg bundle: $D2nOut"
}
"Bundled dcm2niix.exe smoke check passed (exit 3)."

if ($App -eq 'synthseg') {
    '--- Positive check: real synthseg.exe inference on synthetic 32x32x32 NIfTI-1 phantom'
    $SmokeRoot = 'C:\e2e\smoke-synthseg'
    if (Test-Path -LiteralPath $SmokeRoot) {
        Remove-Item -LiteralPath $SmokeRoot -Recurse -Force
    }
    $SmokeOutDir = Join-Path $SmokeRoot 'out'
    New-Item -ItemType Directory -Force $SmokeOutDir | Out-Null
    $SmokeNii = Join-Path $SmokeRoot 'smoke_t1.nii'

    # Build a valid 32x32x32 float32 NIfTI-1 volume (348-byte header + 4-byte extender + voxels)
    # with 1 mm RAS sform so the real SynthSeg CLI + ONNX Runtime execute end-to-end.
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
    $Stream = [IO.File]::OpenWrite($SmokeNii)
    try {
        $Stream.Write($Header, 0, $Header.Length)
        $Stream.Write($VoxelBytes, 0, $VoxelBytes.Length)
    }
    finally {
        $Stream.Dispose()
    }

    & (Join-Path $PackageDir 'synthseg\synthseg.exe') $SmokeNii $SmokeOutDir --no-ct --offline --mode fast
    if ($LASTEXITCODE -ne 0) {
        throw "Real synthseg.exe smoke inference failed with exit code $LASTEXITCODE"
    }
    $ExpectedOut = Join-Path $SmokeOutDir 'smoke_t1_synthseg.nii.gz'
    if (-not (Test-Path -LiteralPath $ExpectedOut -PathType Leaf) -or (Get-Item -LiteralPath $ExpectedOut).Length -eq 0) {
        throw "Real synthseg.exe did not emit expected output file $ExpectedOut"
    }
    "Real synthseg.exe smoke inference produced $ExpectedOut ($((Get-Item -LiteralPath $ExpectedOut).Length) bytes)."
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
