param(
    [string]$RunnerExe = "target/debug/pride-runner"
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$RepoRoot = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).Path
$BuildScript = Join-Path $RepoRoot 'scripts' 'build-bundle.ps1'
$VerifyScript = Join-Path $RepoRoot 'scripts' 'verify-bundle.ps1'
$RunnerCandidate = if ([IO.Path]::IsPathRooted($RunnerExe)) { $RunnerExe } else { Join-Path $RepoRoot $RunnerExe }
$RunnerFull = (Resolve-Path -LiteralPath $RunnerCandidate).Path

$TmpBase = if ($env:TMPDIR) { $env:TMPDIR } else { [IO.Path]::GetTempPath() }
$Work = Join-Path $TmpBase ('pride-bundle-test-' + [Guid]::NewGuid().ToString('N'))
[void][IO.Directory]::CreateDirectory($Work)

try {
    Push-Location $RepoRoot

    # 1. Forced rebuild with -OutDir bundle/ and -Zip //.../bundle/old.zip (Linux double-leading
    # slash) must be rejected up front and must preserve the existing bundle and old.zip intact.
    $BundleDir = Join-Path $Work 'bundle'
    [void][IO.Directory]::CreateDirectory($BundleDir)
    $OldZip = Join-Path $BundleDir 'old.zip'
    $Sentinel = 'preserved-existing-zip-bytes'
    Set-Content -LiteralPath $OldZip -Value $Sentinel -NoNewline -Encoding UTF8

    $RunningOnLinux = [bool](Get-Variable -Name IsLinux -ValueOnly -ErrorAction SilentlyContinue)
    $DoubleSlashZip = if ($RunningOnLinux) { '/' + $OldZip } else { $OldZip }
    $TrailingSlashOut = $BundleDir + [IO.Path]::DirectorySeparatorChar

    $RejectedForced = $false
    try {
        & $BuildScript -App probe -OutDir $TrailingSlashOut -RunnerExe $RunnerFull -Zip $DoubleSlashZip -Force
    }
    catch {
        $RejectedForced = $_.Exception.Message -like '*-Zip path*must not be inside -OutDir*'
    }
    if (-not $RejectedForced) {
        throw "Expected forced rebuild with -Zip '$DoubleSlashZip' inside -OutDir '$TrailingSlashOut' to be rejected"
    }
    if (-not (Test-Path -LiteralPath $OldZip -PathType Leaf)) {
        throw "Existing ZIP '$OldZip' was deleted despite up-front containment rejection"
    }
    $ActualSentinel = Get-Content -LiteralPath $OldZip -Raw -Encoding UTF8
    if ($ActualSentinel -ne $Sentinel) {
        throw "Existing ZIP '$OldZip' contents changed after rejected forced rebuild"
    }

    # 2. Fresh output path with double-leading-slash ZIP inside it must fail BEFORE publishing.
    $FreshBundle = Join-Path $Work 'fresh-bundle'
    $FreshZip = Join-Path $FreshBundle 'out.zip'
    $FreshDoubleSlashZip = if ($RunningOnLinux) { '/' + $FreshZip } else { $FreshZip }
    $RejectedFresh = $false
    try {
        & $BuildScript -App probe -OutDir $FreshBundle -RunnerExe $RunnerFull -Zip $FreshDoubleSlashZip
    }
    catch {
        $RejectedFresh = $_.Exception.Message -like '*-Zip path*must not be inside -OutDir*'
    }
    if (-not $RejectedFresh) {
        throw "Expected fresh build with -Zip '$FreshDoubleSlashZip' inside -OutDir '$FreshBundle' to be rejected"
    }
    if (Test-Path -LiteralPath $FreshBundle) {
        throw "Fresh output directory '$FreshBundle' must not be created when -Zip containment check fails"
    }

    # 3. Valid standalone bundle + external ZIP must both succeed and verify cleanly.
    $ValidBundle = Join-Path $Work 'valid-bundle'
    $ValidZip = Join-Path $Work 'valid-bundle.zip'
    & $BuildScript -App probe -OutDir $ValidBundle -RunnerExe $RunnerFull -Zip $ValidZip
    & $VerifyScript -Bundle $ValidBundle
    if (-not (Test-Path -LiteralPath $ValidZip -PathType Leaf)) {
        throw "Expected standalone ZIP '$ValidZip' to be created"
    }

    # 4. verify-bundle.ps1 must tie DLL allowlisting strictly to app.toml id (not directory existence):
    #    planting a fake synthseg\rogue.dll inside a probe bundle (even with updated manifests) must fail.
    $SpoofBundle = Join-Path $Work 'spoof-probe-bundle'
    Copy-Item -LiteralPath $ValidBundle -Destination $SpoofBundle -Recurse
    $SpoofPkg = Join-Path $SpoofBundle 'inlineNeurodeskProbe'
    $SpoofSub = Join-Path $SpoofPkg 'synthseg'
    [void][IO.Directory]::CreateDirectory($SpoofSub)
    $RogueDll = Join-Path $SpoofSub 'rogue.dll'
    Set-Content -LiteralPath $RogueDll -Value 'not-a-real-dll' -NoNewline -Encoding ASCII
    $RogueHash = (Get-FileHash -LiteralPath $RogueDll -Algorithm SHA256).Hash.ToUpperInvariant()
    Add-Content -LiteralPath (Join-Path $SpoofPkg 'PACKAGE-MANIFEST.txt') -Value "$RogueHash  synthseg/rogue.dll" -Encoding UTF8
    $UpdatedPkgHash = (Get-FileHash -LiteralPath (Join-Path $SpoofPkg 'PACKAGE-MANIFEST.txt') -Algorithm SHA256).Hash.ToUpperInvariant()
    $BundleManifestPath = Join-Path $SpoofBundle 'BUNDLE-MANIFEST.txt'
    $UpdatedOuterLines = @(Get-Content -LiteralPath $BundleManifestPath | ForEach-Object {
        if ($_ -match '^([0-9A-Fa-f]{64})  (.+PACKAGE-MANIFEST\.txt)$') {
            "$UpdatedPkgHash  $($Matches[2])"
        }
        else { $_ }
    })
    $UpdatedOuterLines += "$RogueHash  inlineNeurodeskProbe$([IO.Path]::DirectorySeparatorChar)synthseg$([IO.Path]::DirectorySeparatorChar)rogue.dll"
    Set-Content -LiteralPath $BundleManifestPath -Value $UpdatedOuterLines -Encoding UTF8
    $RejectedRogueDll = $false
    try {
        & $VerifyScript -Bundle $SpoofBundle
    }
    catch {
        $RejectedRogueDll = $_.Exception.Message -like "*Unexpected or unrecognized DLL/native addon in 'probe' bundle*"
    }
    if (-not $RejectedRogueDll) {
        throw "verify-bundle.ps1 failed to reject rogue DLL placed under synthseg/ in a probe bundle"
    }

    # 4b. verify-bundle.ps1 must also reject stray native .node addons outside allowed subtrees.
    $SpoofNodeBundle = Join-Path $Work 'spoof-node-bundle'
    Copy-Item -LiteralPath $ValidBundle -Destination $SpoofNodeBundle -Recurse
    $SpoofNodePkg = Join-Path $SpoofNodeBundle 'inlineNeurodeskProbe'
    $RogueNode = Join-Path $SpoofNodePkg 'rogue.node'
    Set-Content -LiteralPath $RogueNode -Value 'not-a-real-node-addon' -NoNewline -Encoding ASCII
    $RogueNodeHash = (Get-FileHash -LiteralPath $RogueNode -Algorithm SHA256).Hash.ToUpperInvariant()
    Add-Content -LiteralPath (Join-Path $SpoofNodePkg 'PACKAGE-MANIFEST.txt') -Value "$RogueNodeHash  rogue.node" -Encoding UTF8
    $UpdatedNodePkgHash = (Get-FileHash -LiteralPath (Join-Path $SpoofNodePkg 'PACKAGE-MANIFEST.txt') -Algorithm SHA256).Hash.ToUpperInvariant()
    $NodeBundleManifest = Join-Path $SpoofNodeBundle 'BUNDLE-MANIFEST.txt'
    $UpdatedNodeOuter = @(Get-Content -LiteralPath $NodeBundleManifest | ForEach-Object {
        if ($_ -match '^([0-9A-Fa-f]{64})  (.+PACKAGE-MANIFEST\.txt)$') {
            "$UpdatedNodePkgHash  $($Matches[2])"
        }
        else { $_ }
    })
    $UpdatedNodeOuter += "$RogueNodeHash  inlineNeurodeskProbe$([IO.Path]::DirectorySeparatorChar)rogue.node"
    Set-Content -LiteralPath $NodeBundleManifest -Value $UpdatedNodeOuter -Encoding UTF8
    $RejectedRogueNode = $false
    try {
        & $VerifyScript -Bundle $SpoofNodeBundle
    }
    catch {
        $RejectedRogueNode = $_.Exception.Message -like "*Unexpected or unrecognized DLL/native addon in 'probe' bundle*"
    }
    if (-not $RejectedRogueNode) {
        throw "verify-bundle.ps1 failed to reject rogue .node addon placed in a probe bundle"
    }

    # 4c. verify-bundle.ps1 must enforce the zero-DLL / zero-.node rule for WASM bundles (`brainchop`)
    #     even if a recognized VC++ runtime DLL is present and listed in both manifests.
    $ZeroDllBundle = Join-Path $Work 'spoof-brainchop-zerodll'
    Copy-Item -LiteralPath $ValidBundle -Destination $ZeroDllBundle -Recurse
    $ZeroPkg = Join-Path $ZeroDllBundle 'inlineNeurodeskProbe'
    $ZeroManifestPath = Join-Path $ZeroPkg 'app.toml'
    $ZeroToml = (Get-Content -LiteralPath $ZeroManifestPath -Raw -Encoding UTF8) -replace '(?m)^id\s*=\s*"probe"', 'id = "brainchop"'
    Set-Content -LiteralPath $ZeroManifestPath -Value $ZeroToml -NoNewline -Encoding UTF8
    foreach ($ReqRel in @(
        'dcm2niix.LICENSE',
        (Join-Path 'brainchop' 'LICENSE'),
        (Join-Path 'brainchop' 'NOTICE'),
        (Join-Path 'brainchop' (Join-Path 'app' (Join-Path 'node_modules' (Join-Path '@brainchop' (Join-Path 'core' 'THIRD_PARTY_NOTICES.md'))))),
        (Join-Path 'brainchop' (Join-Path 'licenses' (Join-Path 'node' 'LICENSE'))),
        'msvcp140.dll'
    )) {
        $Full = Join-Path $ZeroPkg $ReqRel
        [void][IO.Directory]::CreateDirectory((Split-Path -Parent $Full))
        Set-Content -LiteralPath $Full -Value 'test-notice-or-dll' -NoNewline -Encoding ASCII
    }
    $ZeroPkgResolved = (Resolve-Path -LiteralPath $ZeroPkg).Path
    $ZeroPkgWithSep = $ZeroPkgResolved.TrimEnd('\', '/') + [IO.Path]::DirectorySeparatorChar
    $ZeroPkgLines = @('Neurodesk PRIDE package: brainchop', '', 'SHA-256  path')
    $ZeroPkgLines += @(Get-ChildItem -LiteralPath $ZeroPkgResolved -Recurse -Force) |
        Where-Object { -not $_.PSIsContainer -and $_.Name -ne 'PACKAGE-MANIFEST.txt' } |
        Sort-Object FullName |
        ForEach-Object {
            '{0}  {1}' -f (Get-FileHash -LiteralPath $_.FullName -Algorithm SHA256).Hash.ToUpperInvariant(), $_.FullName.Substring($ZeroPkgWithSep.Length).Replace('\', '/')
        }
    Set-Content -LiteralPath (Join-Path $ZeroPkg 'PACKAGE-MANIFEST.txt') -Value $ZeroPkgLines -Encoding UTF8
    $ZeroRootResolved = (Resolve-Path -LiteralPath $ZeroDllBundle).Path
    $ZeroRootWithSep = $ZeroRootResolved.TrimEnd('\', '/') + [IO.Path]::DirectorySeparatorChar
    $ZeroOuterLines = @('Neurodesk PRIDE bundle: brainchop', '', 'SHA-256  path')
    $ZeroOuterLines += @(Get-ChildItem -LiteralPath $ZeroRootResolved -Recurse -Force) |
        Where-Object { -not $_.PSIsContainer -and $_.Name -ne 'BUNDLE-MANIFEST.txt' } |
        Sort-Object FullName |
        ForEach-Object {
            '{0}  {1}' -f (Get-FileHash -LiteralPath $_.FullName -Algorithm SHA256).Hash.ToUpperInvariant(), $_.FullName.Substring($ZeroRootWithSep.Length)
        }
    Set-Content -LiteralPath (Join-Path $ZeroDllBundle 'BUNDLE-MANIFEST.txt') -Value $ZeroOuterLines -Encoding UTF8
    $RejectedZeroDll = $false
    try {
        & $VerifyScript -Bundle $ZeroDllBundle
    }
    catch {
        $RejectedZeroDll = $_.Exception.Message -like "*Zero-DLL bundle 'brainchop' must not contain native library*"
    }
    if (-not $RejectedZeroDll) {
        throw "verify-bundle.ps1 failed to reject msvcp140.dll in a zero-DLL brainchop bundle"
    }

    # 5. install-bundle.ps1 fresh install + atomic upgrade into a clean PRIDE root must pass self-check.
    $InstallScript = Join-Path $RepoRoot 'scripts' 'install-bundle.ps1'
    $PrideRoot = Join-Path $Work 'pride-root'
    & $InstallScript -Bundle $ValidBundle -PrideRoot $PrideRoot
    if (-not (Test-Path -LiteralPath (Join-Path $PrideRoot 'inlineNeurodeskProbe\pride-runner.exe') -PathType Leaf)) {
        throw "install-bundle.ps1 did not install inlineNeurodeskProbe"
    }
    if (-not (Test-Path -LiteralPath (Join-Path $PrideRoot 'packageconfiguration\Probe.xml') -PathType Leaf)) {
        throw "install-bundle.ps1 did not install packageconfiguration\Probe.xml"
    }
    # Re-installing (upgrade) must replace cleanly with zero leftover backup/staging dirs.
    & $InstallScript -Bundle $ValidBundle -PrideRoot $PrideRoot
    $Leftover = @(Get-ChildItem -LiteralPath $PrideRoot -Force | Where-Object { $_.Name -like '.install-*' })
    if ($Leftover.Count -ne 0) {
        throw "install-bundle.ps1 left temporary install directories behind: $($Leftover.Name -join ', ')"
    }

    Write-Host 'All bundle-script containment and installer regression checks passed.'
}
finally {
    Pop-Location -ErrorAction SilentlyContinue
    if (Test-Path -LiteralPath $Work) {
        Remove-Item -LiteralPath $Work -Recurse -Force
    }
}
