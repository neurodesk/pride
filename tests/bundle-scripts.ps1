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

    # 6. build-bundle.ps1 must have zero hardcoded GitHub release download URLs (all archive URLs
    #    and archive SHA-256 pins live exclusively in apps/<app>/app.toml).
    $BuildScriptText = Get-Content -LiteralPath $BuildScript -Raw -Encoding UTF8
    if ($BuildScriptText -match 'releases/download') {
        throw "scripts/build-bundle.ps1 must not hardcode GitHub releases/download URLs; read them from validate-manifest --json"
    }

    # 7. -ShowPins must resolve single-source pins and archive layouts dynamically from app.toml
    #    (no hardcoded archive hashes in tests so manifest-only sync PRs stay green).
    $Utf8NoBom = New-Object 'System.Text.UTF8Encoding' $false
    $TsManifestPath = Join-Path $RepoRoot (Join-Path 'apps' (Join-Path 'totalsegmentator' 'app.toml'))
    $TsManifest = (& $RunnerFull validate-manifest --manifest $TsManifestPath --json | Out-String) | ConvertFrom-Json
    $TsCli = @($TsManifest.assets | Where-Object { $_.id -eq $TsManifest.webapp.cli_asset_id })[0]
    $TsD2n = @($TsManifest.assets | Where-Object { $_.id -eq $TsManifest.webapp.dcm2niix_asset_id })[0]
    $TsPins = (& $BuildScript -App totalsegmentator -RunnerExe $RunnerFull -ShowPins | Out-String) | ConvertFrom-Json
    if ($TsPins.install_dir -ne $TsManifest.pride.install_dir `
        -or $TsPins.layout -ne $TsManifest.webapp.archive_layout `
        -or $TsPins.sub_dir -ne 'totalsegmentator' `
        -or $TsPins.entry_exe -ne 'totalsegmentator.exe' `
        -or $TsPins.app_zip_url -ne $TsCli.source_url `
        -or $TsPins.app_zip_sha256 -ne $TsCli.archive_sha256.ToUpperInvariant() `
        -or $TsPins.dcm2niix_zip_url -ne $TsD2n.source_url `
        -or $TsPins.dcm2niix_zip_sha256 -ne $TsD2n.archive_sha256.ToUpperInvariant()) {
        throw "Unexpected totalsegmentator -ShowPins output: $($TsPins | ConvertTo-Json -Compress)"
    }

    # 7b. Mutating archive_sha256 and source_url in a temp manifest proves build-bundle.ps1 follows app.toml.
    $MutatedTsManifest = Join-Path $Work 'mutated-totalseg-app.toml'
    $TsToml = Get-Content -LiteralPath $TsManifestPath -Raw -Encoding UTF8
    $SyntheticSha = 'a1b2c3d4' * 8
    $SyntheticUrl = 'https://github.com/neurodesk/webapps/releases/download/totalsegmentator-v9.9.20990101/totalsegmentator-9.9.20990101-windows-x64.zip'
    $MutatedTsToml = $TsToml.Replace($TsCli.archive_sha256, $SyntheticSha).Replace($TsCli.source_url, $SyntheticUrl)
    [IO.File]::WriteAllText($MutatedTsManifest, $MutatedTsToml, $Utf8NoBom)
    $MutatedPins = (& $BuildScript -App totalsegmentator -RunnerExe $RunnerFull -ManifestPath $MutatedTsManifest -ShowPins | Out-String) | ConvertFrom-Json
    if ($MutatedPins.app_zip_sha256 -ne $SyntheticSha.ToUpperInvariant() -or $MutatedPins.app_zip_url -ne $SyntheticUrl) {
        throw "build-bundle.ps1 did not follow mutated manifest pins: $($MutatedPins | ConvertTo-Json -Compress)"
    }

    $SynthSrPins = (& $BuildScript -App synthsr -RunnerExe $RunnerFull -ShowPins | Out-String) | ConvertFrom-Json
    if ($SynthSrPins.layout -ne 'flat' -or $SynthSrPins.sub_dir -ne 'synthsr' -or $SynthSrPins.entry_exe -ne 'synthsr.exe') {
        throw "Unexpected synthsr -ShowPins output: $($SynthSrPins | ConvertTo-Json -Compress)"
    }

    $QsmManifestPath = Join-Path $RepoRoot (Join-Path 'apps' (Join-Path 'qsmxt' 'app.toml'))
    $QsmManifest = (& $RunnerFull validate-manifest --manifest $QsmManifestPath --json | Out-String) | ConvertFrom-Json
    $QsmAsset = @($QsmManifest.assets | Where-Object { $_.id -eq 'qsmxt' })[0]
    $QsmPins = (& $BuildScript -App qsmxt -RunnerExe $RunnerFull -ShowPins | Out-String) | ConvertFrom-Json
    if ($QsmPins.qsmxt_zip_url -ne $QsmAsset.source_url -or $QsmPins.qsmxt_zip_sha256 -ne $QsmAsset.archive_sha256.ToUpperInvariant()) {
        throw "Unexpected qsmxt -ShowPins output: $($QsmPins | ConvertTo-Json -Compress)"
    }

    # 8a. QSMxT manifest with disagreeing archive_sha256 between qsmxt and dcm2niix assets must fail.
    $BadQsmManifest = Join-Path $Work 'bad-qsmxt-app.toml'
    $QsmToml = Get-Content -LiteralPath $QsmManifestPath -Raw -Encoding UTF8
    $FirstMatch = [regex]::Match($QsmToml, [regex]::Escape("archive_sha256 = `"$($QsmAsset.archive_sha256)`""))
    if (-not $FirstMatch.Success) { throw 'Could not locate qsmxt archive_sha256 for negative test' }
    $BadQsmToml = $QsmToml.Substring(0, $FirstMatch.Index) + 'archive_sha256 = "' + ('0' * 64) + '"' + $QsmToml.Substring($FirstMatch.Index + $FirstMatch.Length)
    [IO.File]::WriteAllText($BadQsmManifest, $BadQsmToml, $Utf8NoBom)
    $RejectedQsmDrift = $false
    try {
        & $BuildScript -App qsmxt -RunnerExe $RunnerFull -ManifestPath $BadQsmManifest -ShowPins | Out-Null
    }
    catch {
        $RejectedQsmDrift = $_.Exception.Message -like "*must share identical source_url and archive_sha256*"
    }
    if (-not $RejectedQsmDrift) {
        throw "build-bundle.ps1 failed to reject disagreeing qsmxt/dcm2niix archive_sha256 pins"
    }

    # 8b. Unknown dcm2niix release tag must fail closed on missing license SHA-256 pin.
    $BadTagManifest = Join-Path $Work 'bad-tag-app.toml'
    $BadTagToml = $TsToml.Replace($TsD2n.source_url, 'https://github.com/rordenlab/dcm2niix/releases/download/v9.9.99999999/dcm2niix_win.zip')
    [IO.File]::WriteAllText($BadTagManifest, $BadTagToml, $Utf8NoBom)
    $RejectedUnknownTag = $false
    try {
        & $BuildScript -App totalsegmentator -RunnerExe $RunnerFull -ManifestPath $BadTagManifest -ShowPins | Out-Null
    }
    catch {
        $RejectedUnknownTag = $_.Exception.Message -like "*No pinned dcm2niix license.txt SHA-256*"
    }
    if (-not $RejectedUnknownTag) {
        throw "build-bundle.ps1 failed to reject unknown dcm2niix tag with no pinned license SHA-256"
    }

    # 8c. Invalid manifest (non-HTTPS source_url) must fail manifest validation before JSON parsing.
    $BadUrlManifest = Join-Path $Work 'bad-url-app.toml'
    $BadUrlToml = $TsToml.Replace('https://github.com/neurodesk/webapps', 'http://github.com/neurodesk/webapps')
    [IO.File]::WriteAllText($BadUrlManifest, $BadUrlToml, $Utf8NoBom)
    $RejectedBadUrl = $false
    try {
        & $BuildScript -App totalsegmentator -RunnerExe $RunnerFull -ManifestPath $BadUrlManifest -ShowPins | Out-Null
    }
    catch {
        $RejectedBadUrl = $_.Exception.Message -like "*Manifest validation failed*"
    }
    if (-not $RejectedBadUrl) {
        throw "build-bundle.ps1 failed to reject invalid non-HTTPS source_url manifest"
    }

    Write-Host 'All bundle-script containment, single-source pin, and installer regression checks passed.'
}
finally {
    Pop-Location -ErrorAction SilentlyContinue
    if (Test-Path -LiteralPath $Work) {
        Remove-Item -LiteralPath $Work -Recurse -Force
    }
}
