<#
.SYNOPSIS
Verify offline Windows bundles inside a clean Windows Server Core container (standing in for a
Philips PRIDE scanner host with no VC++ runtime or with Visual C++ 2015-2019 14.29).

.DESCRIPTION
- For `-App synthseg` and `-App flames`:
  1. Negative control: copies the bundled webapp tree, removes the 8 app-local VC++ 14.40+ DLLs
     next to `onnxruntime_binding.node`, and asserts `<app>.exe self-check` fails with
     `ERR_DLOPEN_FAILED`.
  2. Positive bundle check: runs `pride-runner.exe self-check`, verifies bundled `dcm2niix.exe -v`,
     validates the mounted asymmetric Classic MR DICOM phantom with `pride-runner.exe check-source`,
     and executes full `pride-runner.exe replay` (DICOM -> dcm2niix -> webapp CLI -> Classic MR
     DICOM publication + `job-summary.json` assertions) in a fresh container-local workspace.
- For `-App synthsr`:
  1. Negative control: verifies `dxgi.dll`, removes the 8 app-local VC++ 14.40+ DLLs, and asserts
     `synthsr.exe --self-check` fails due to missing VC++ runtime DLLs / entry points.
  2. Positive bundle check: `self-check`, `dcm2niix.exe -v`, `check-source`, and full
     `pride-runner.exe replay` (`nifti-grid` 1 mm isotropic derived Classic MR DICOM).
- For `-App n4` and `-App brainchop`:
  Pure-WASM zero-DLL bundles: runs `self-check`, `dcm2niix.exe -v`, `check-source`, and full
  `pride-runner.exe replay` (`model=mindmap-fast` for `brainchop`, plus physical LPS centroid
  preservation check on `n4` output via `make_phantom.exe --verify-centroid`).
- For `-App qsmxt`:
  Runs the DLL-removal negative control (on `none`), `pride-runner.exe self-check --manifest app.toml`,
  `dcm2niix.exe -v`, and `qsmxt.exe` subcommand CLI contract checks.
#>
param(
    [ValidateSet('synthseg', 'qsmxt', 'synthsr', 'flames', 'n4', 'brainchop')]
    [string]$App = 'synthseg',
    [ValidateSet('none', 'vc2019')]
    [string]$SystemRuntime = 'none',
    [string]$Bundle = 'C:\e2e\bundle',
    [string]$PhantomDir = '',
    [string]$VerifierExe = 'C:\e2e\tools\make_phantom.exe',
    [switch]$SkipRamCheck
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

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
    'synthseg'  = 'inlineSynthSegPride'
    'synthsr'   = 'inlineSynthSRPride'
    'flames'    = 'inlineFLAMeSPride'
    'n4'        = 'inlineN4Pride'
    'brainchop' = 'inlineBrainchopPride'
    'qsmxt'     = 'inlineQSMxTPride'
}
$PackageDir = Join-Path $Bundle $PackageDirMap[$App]
$RunnerExe = Join-Path $PackageDir 'pride-runner.exe'
$ManifestPath = Join-Path $PackageDir 'app.toml'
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
elseif ($App -in @('n4', 'brainchop')) {
    # n4.exe, brainchop.exe, runtime/node.exe, and dcm2niix.exe (v1.0.20261029) are statically
    # linked with zero VC++ runtime imports; positive execution in a clean Server Core container
    # proves zero CRT dependency.
    "--- Static/WASM bundle ($App): no VC++ DLL dependency expected; verifying directly on container"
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
$SelfCheckArgs = @('self-check', '--manifest', $ManifestPath)
if ($SkipRamCheck) {
    $SelfCheckArgs += '--skip-ram-check'
}
& $RunnerExe @SelfCheckArgs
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
'Bundled dcm2niix.exe smoke check passed (exit 3).'

if ($App -in @('synthseg', 'synthsr', 'flames', 'n4', 'brainchop')) {
    $DefaultPhantomMap = @{
        'synthseg'  = 'C:\e2e\phantoms\brain-160mm'
        'n4'        = 'C:\e2e\phantoms\brain-160mm'
        'brainchop' = 'C:\e2e\phantoms\brain-160mm'
        'flames'    = 'C:\e2e\phantoms\flair-160mm'
        'synthsr'   = 'C:\e2e\phantoms\t1w-32mm'
    }
    $EffectivePhantomDir = if ([string]::IsNullOrWhiteSpace($PhantomDir)) { $DefaultPhantomMap[$App] } else { $PhantomDir }
    if (-not (Test-Path -LiteralPath $EffectivePhantomDir -PathType Container)) {
        throw "Asymmetric Classic MR phantom directory not found for ${App}: $EffectivePhantomDir"
    }

    "--- Positive check: pride-runner.exe check-source on $EffectivePhantomDir"
    & $RunnerExe check-source $EffectivePhantomDir
    if ($LASTEXITCODE -ne 0) {
        throw "pride-runner.exe check-source failed for $EffectivePhantomDir (exit $LASTEXITCODE)"
    }

    # Use a fresh container-local workspace so sequential `none` and `vc2019` runs never collide
    # on the shared host-mounted C:\e2e bind directory.
    $ReplayBase = "C:\replay\$App-$SystemRuntime"
    if (Test-Path -LiteralPath $ReplayBase) {
        Remove-Item -LiteralPath $ReplayBase -Recurse -Force
    }
    New-Item -ItemType Directory -Force $ReplayBase | Out-Null
    $ReplayOut = Join-Path $ReplayBase 'out'
    $ReplayWork = "$ReplayOut.work"

    $ReplayArgs = @(
        'replay',
        '--manifest', $ManifestPath,
        '--input-dir', $EffectivePhantomDir,
        '--output-dir', $ReplayOut
    )
    if ($SkipRamCheck) {
        $ReplayArgs += '--skip-ram-check'
    }
    if ($App -eq 'brainchop') {
        # Trailing positional options MUST follow all flags (clap trailing_var_arg).
        $ReplayArgs += 'model=mindmap-fast'
    }

    "--- Positive check: full pride-runner.exe replay for $App ($SystemRuntime)"
    $Sw = [Diagnostics.Stopwatch]::StartNew()
    & $RunnerExe @ReplayArgs
    $ReplayExit = $LASTEXITCODE
    $Sw.Stop()
    if ($ReplayExit -ne 0) {
        $SummaryOnFail = Join-Path $ReplayWork 'job-summary.json'
        if (Test-Path -LiteralPath $SummaryOnFail -PathType Leaf) {
            Write-Host '--- Failure job-summary.json ---'
            Get-Content -LiteralPath $SummaryOnFail
        }
        throw "pride-runner.exe replay failed for $App ($SystemRuntime) with exit code $ReplayExit after $([math]::Round($Sw.Elapsed.TotalSeconds, 1))s"
    }

    $PublishedAll = @(Get-ChildItem -LiteralPath $ReplayOut -Force)
    $PublishedDicoms = @($PublishedAll | Where-Object { -not $_.PSIsContainer -and $_.Name -match '^S01_IM_\d{4}\.dcm$' })
    if ($PublishedAll.Count -eq 0 -or $PublishedDicoms.Count -ne $PublishedAll.Count) {
        throw "Published directory $ReplayOut must contain only S01_IM_XXXX.dcm files (found $($PublishedAll.Count) items, $($PublishedDicoms.Count) matching)"
    }
    if ($App -eq 'synthsr') {
        if ($PublishedDicoms.Count -lt 32) {
            throw "Expected at least 32 derived Classic MR DICOM slices for $App nifti-grid output, found $($PublishedDicoms.Count)"
        }
    }
    elseif ($PublishedDicoms.Count -ne 32) {
        throw "Expected 32 derived Classic MR DICOM slices for $App, found $($PublishedDicoms.Count)"
    }

    $SummaryPath = Join-Path $ReplayWork 'job-summary.json'
    if (-not (Test-Path -LiteralPath $SummaryPath -PathType Leaf)) {
        throw "Expected job-summary.json at $SummaryPath"
    }
    $Summary = Get-Content -LiteralPath $SummaryPath -Raw -Encoding UTF8 | ConvertFrom-Json
    if ($Summary.status -ne 'succeeded') {
        throw "Unexpected job-summary status for ${App}: $($Summary.status)"
    }
    if ($Summary.app_id -ne $App) {
        throw "Unexpected job-summary app_id: expected '$App', got '$($Summary.app_id)'"
    }
    if ([int]$Summary.published_file_count -ne $PublishedDicoms.Count) {
        throw "job-summary published_file_count ($($Summary.published_file_count)) disagrees with disk count ($($PublishedDicoms.Count))"
    }
    $InBounds = [double]$Summary.metrics.in_bounds_fraction
    if ($InBounds -lt 0.5) {
        throw "job-summary metrics.in_bounds_fraction ($InBounds) is below 0.5 for $App"
    }
    $NonzeroVoxels = [int]$Summary.metrics.nonzero_voxels
    if ($App -ne 'flames' -and $NonzeroVoxels -le 0) {
        throw "Expected nonzero_voxels > 0 for $App replay, got $NonzeroVoxels"
    }
    if ($App -eq 'brainchop' -and $Summary.metrics.option_model -ne 'mindmap-fast') {
        throw "Expected brainchop job-summary metrics.option_model = 'mindmap-fast', got '$($Summary.metrics.option_model)'"
    }

    if ($App -eq 'n4') {
        if (-not (Test-Path -LiteralPath $VerifierExe -PathType Leaf)) {
            throw "Required geometry verifier executable not found for n4 check: $VerifierExe"
        }
        "--- Geometry check: verifying physical LPS centroid and bright-landmark preservation for n4 output"
        & $VerifierExe --verify-centroid $EffectivePhantomDir $ReplayOut 4.0
        if ($LASTEXITCODE -ne 0) {
            throw "Physical LPS centroid/landmark verification failed for n4 replay output (exit $LASTEXITCODE)"
        }
    }

    "Real $App replay ($SystemRuntime) succeeded in $([math]::Round($Sw.Elapsed.TotalSeconds, 1))s: $($PublishedDicoms.Count) DICOMs, in_bounds_fraction=$([math]::Round($InBounds, 4)), nonzero_voxels=$NonzeroVoxels."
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
