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

    # 4c. verify-bundle.ps1 must enforce the zero-DLL / zero-.node rule declared in [packaging]
    #     (`disallow_native_libs = true`) even if a recognized VC++ runtime DLL is present and listed in both manifests.
    $ZeroDllBundle = Join-Path $Work 'spoof-brainchop-zerodll'
    Copy-Item -LiteralPath $ValidBundle -Destination $ZeroDllBundle -Recurse
    $ZeroPkg = Join-Path $ZeroDllBundle 'inlineNeurodeskProbe'
    $ZeroManifestPath = Join-Path $ZeroPkg 'app.toml'
    $ZeroToml = (Get-Content -LiteralPath $ZeroManifestPath -Raw -Encoding UTF8) `
        -replace '(?m)^id\s*=\s*"probe"', 'id = "brainchop"' `
        -replace '(?m)^disallow_native_libs\s*=\s*false', 'disallow_native_libs = true'
    [IO.File]::WriteAllText($ZeroManifestPath, $ZeroToml, (New-Object 'System.Text.UTF8Encoding' $false))
    foreach ($ReqRel in @('msvcp140.dll')) {
        $Full = Join-Path $ZeroPkg $ReqRel
        [void][IO.Directory]::CreateDirectory((Split-Path -Parent $Full))
        Set-Content -LiteralPath $Full -Value 'test-dll' -NoNewline -Encoding ASCII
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

    # 4d. verify-bundle.ps1 TOML parser must handle commas inside quoted notice filenames and
    #     multiline strings containing '[packaging]', and enforce -ExpectedManifest byte pinning.
    $TomlEdgeBundle = Join-Path $Work 'toml-edge-bundle'
    Copy-Item -LiteralPath $ValidBundle -Destination $TomlEdgeBundle -Recurse
    $TomlEdgePkg = Join-Path $TomlEdgeBundle 'inlineNeurodeskProbe'
    Set-Content -LiteralPath (Join-Path $TomlEdgePkg 'NOTICE,2026.txt') -Value 'third-party notice with comma' -NoNewline -Encoding ASCII
    $TomlEdgeManifest = Join-Path $TomlEdgePkg 'app.toml'
    $TomlEdgeText = @'
id = "probe"
version = "0.1.0"
runtime_tier = "native-cli"
"webapp.example" = "not-a-webapp-table"
description = """
Multiline string containing a decoy table header:
[packaging]
disallow_native_libs = true
"""

[pride]
package_name = "Neurodesk PRIDE Scanner Probe"
install_dir = "inlineNeurodeskProbe"
entrypoint = "pride-launch.pl"
work_dir_name = "probe-work"

[inputs]
min_series = 1
max_series = 64

[packaging]
requires_vc_runtime = false
disallow_native_libs = false
required_notices = ["NOTICE\U0000002C2026.txt"]
'@
    [IO.File]::WriteAllText($TomlEdgeManifest, $TomlEdgeText, (New-Object 'System.Text.UTF8Encoding' $false))
    $TomlPkgWithSep = (Resolve-Path -LiteralPath $TomlEdgePkg).Path.TrimEnd('\', '/') + [IO.Path]::DirectorySeparatorChar
    $TomlPkgLines = @('Neurodesk PRIDE package: probe', '', 'SHA-256  path')
    $TomlPkgLines += @(Get-ChildItem -LiteralPath $TomlEdgePkg -Recurse -Force) |
        Where-Object { -not $_.PSIsContainer -and $_.Name -ne 'PACKAGE-MANIFEST.txt' } |
        Sort-Object FullName |
        ForEach-Object {
            '{0}  {1}' -f (Get-FileHash -LiteralPath $_.FullName -Algorithm SHA256).Hash.ToUpperInvariant(), $_.FullName.Substring($TomlPkgWithSep.Length).Replace('\', '/')
        }
    [IO.File]::WriteAllLines((Join-Path $TomlEdgePkg 'PACKAGE-MANIFEST.txt'), $TomlPkgLines, (New-Object 'System.Text.UTF8Encoding' $false))
    $TomlRootResolved = (Resolve-Path -LiteralPath $TomlEdgeBundle).Path
    $TomlRootWithSep = $TomlRootResolved.TrimEnd('\', '/') + [IO.Path]::DirectorySeparatorChar
    $TomlOuterLines = @('Neurodesk PRIDE bundle: probe', '', 'SHA-256  path')
    $TomlOuterLines += @(Get-ChildItem -LiteralPath $TomlRootResolved -Recurse -Force) |
        Where-Object { -not $_.PSIsContainer -and $_.Name -ne 'BUNDLE-MANIFEST.txt' } |
        Sort-Object FullName |
        ForEach-Object {
            '{0}  {1}' -f (Get-FileHash -LiteralPath $_.FullName -Algorithm SHA256).Hash.ToUpperInvariant(), $_.FullName.Substring($TomlRootWithSep.Length)
        }
    [IO.File]::WriteAllLines((Join-Path $TomlEdgeBundle 'BUNDLE-MANIFEST.txt'), $TomlOuterLines, (New-Object 'System.Text.UTF8Encoding' $false))
    & $VerifyScript -Bundle $TomlEdgeBundle
    $RejectedManifestDrift = $false
    try {
        & $VerifyScript -Bundle $TomlEdgeBundle -ExpectedManifest (Join-Path $RepoRoot (Join-Path 'apps' (Join-Path 'probe' 'app.toml')))
    }
    catch {
        $RejectedManifestDrift = $_.Exception.Message -like '*does not match expected manifest*'
    }
    if (-not $RejectedManifestDrift) {
        throw 'verify-bundle.ps1 -ExpectedManifest failed to reject modified app.toml'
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

    # 5b. install-bundle.ps1 must reject out-of-sync XML and roll back to the previous working install.
    $DriftedBundle = Join-Path $Work 'drifted-xml-bundle'
    Copy-Item -LiteralPath $ValidBundle -Destination $DriftedBundle -Recurse
    $DriftedXmlPath = Join-Path $DriftedBundle (Join-Path 'packageconfiguration' 'Probe.xml')
    $DriftedXmlText = (Get-Content -LiteralPath $DriftedXmlPath -Raw -Encoding UTF8).Replace('Neurodesk PRIDE Scanner Probe', 'Tampered Probe Name')
    [IO.File]::WriteAllText($DriftedXmlPath, $DriftedXmlText, (New-Object 'System.Text.UTF8Encoding' $false))
    $DriftedRootResolved = (Resolve-Path -LiteralPath $DriftedBundle).Path
    $DriftedRootWithSep = $DriftedRootResolved.TrimEnd('\', '/') + [IO.Path]::DirectorySeparatorChar
    $DriftedOuterLines = @('Neurodesk PRIDE bundle: probe', '', 'SHA-256  path')
    $DriftedOuterLines += @(Get-ChildItem -LiteralPath $DriftedRootResolved -Recurse -Force) |
        Where-Object { -not $_.PSIsContainer -and $_.Name -ne 'BUNDLE-MANIFEST.txt' } |
        Sort-Object FullName |
        ForEach-Object {
            '{0}  {1}' -f (Get-FileHash -LiteralPath $_.FullName -Algorithm SHA256).Hash.ToUpperInvariant(), $_.FullName.Substring($DriftedRootWithSep.Length)
        }
    [IO.File]::WriteAllLines((Join-Path $DriftedBundle 'BUNDLE-MANIFEST.txt'), $DriftedOuterLines, (New-Object 'System.Text.UTF8Encoding' $false))
    $RejectedDriftedXml = $false
    try {
        & $InstallScript -Bundle $DriftedBundle -PrideRoot $PrideRoot
    }
    catch {
        $RejectedDriftedXml = $_.Exception.Message -like '*out of sync*'
    }
    if (-not $RejectedDriftedXml) {
        throw 'install-bundle.ps1 failed to reject out-of-sync PRIDE XML'
    }
    $RestoredXml = Get-Content -LiteralPath (Join-Path $PrideRoot (Join-Path 'packageconfiguration' 'Probe.xml')) -Raw -Encoding UTF8
    if ($RestoredXml -notmatch 'Neurodesk PRIDE Scanner Probe') {
        throw 'install-bundle.ps1 did not roll back previous PRIDE XML after check-xml failure'
    }

    # 5c. uninstall-bundle.ps1 must fail closed when InputRoot is absent, block while an active
    #     <guid>\<work_dir_name>\.pride-job-active marker exists, allow uninstall when only a
    #     completed GUID-level .pride-job.lock directory remains, and cleanly remove package + XML.
    $UninstallScript = Join-Path $RepoRoot 'scripts' 'uninstall-bundle.ps1'
    $MissingInputRoot = Join-Path $Work 'does-not-exist-input-root'
    $RejectedMissingRoot = $false
    try {
        & $UninstallScript -App probe -PrideRoot $PrideRoot -InputRoot $MissingInputRoot
    }
    catch {
        $RejectedMissingRoot = $_.Exception.Message -like '*cannot verify active jobs*'
    }
    if (-not $RejectedMissingRoot) {
        throw 'uninstall-bundle.ps1 failed to fail closed when -InputRoot does not exist'
    }

    $FakeInputRoot = Join-Path $Work 'fake-input-root'
    # Completed job reservation directory at GUID level (.pride-job.lock) must NOT block uninstall.
    [void][IO.Directory]::CreateDirectory((Join-Path $FakeInputRoot (Join-Path 'guid-done-1' '.pride-job.lock')))
    [void][IO.Directory]::CreateDirectory((Join-Path $FakeInputRoot (Join-Path 'guid-done-1' 'probe-work')))

    # Live active job marker inside <guid>\<work_dir_name>\.pride-job-active MUST block uninstall.
    [void][IO.Directory]::CreateDirectory((Join-Path $FakeInputRoot (Join-Path 'guid-active-1' '.pride-job.lock')))
    $FakeActiveWorkDir = Join-Path $FakeInputRoot (Join-Path 'guid-active-1' 'probe-work')
    [void][IO.Directory]::CreateDirectory($FakeActiveWorkDir)
    $FakeActiveMarker = Join-Path $FakeActiveWorkDir '.pride-job-active'
    Set-Content -LiteralPath $FakeActiveMarker -Value 'pid=12345' -NoNewline -Encoding ASCII
    $BlockedUninstall = $false
    try {
        & $UninstallScript -App probe -PrideRoot $PrideRoot -InputRoot $FakeInputRoot
    }
    catch {
        $BlockedUninstall = $_.Exception.Message -like '*active job marker*'
    }
    if (-not $BlockedUninstall) {
        throw 'uninstall-bundle.ps1 failed to refuse uninstall while an active .pride-job-active marker exists'
    }
    Remove-Item -LiteralPath $FakeActiveMarker -Force
    # Verify uninstall works even with TOML Unicode escape in work_dir_name and missing pride-runner.exe.
    $InstalledManifest = Join-Path $PrideRoot (Join-Path 'inlineNeurodeskProbe' 'app.toml')
    $EscapedManifest = (Get-Content -LiteralPath $InstalledManifest -Raw -Encoding UTF8).Replace('work_dir_name = "probe-work"', 'work_dir_name = "probe\u002Dwork"')
    [IO.File]::WriteAllText($InstalledManifest, $EscapedManifest, (New-Object 'System.Text.UTF8Encoding' $false))
    Remove-Item -LiteralPath (Join-Path $PrideRoot (Join-Path 'inlineNeurodeskProbe' 'pride-runner.exe')) -Force
    Set-Content -LiteralPath $FakeActiveMarker -Value 'pid=54321' -NoNewline -Encoding ASCII
    $BlockedEscaped = $false
    try {
        & $UninstallScript -App probe -PrideRoot $PrideRoot -InputRoot $FakeInputRoot
    }
    catch {
        $BlockedEscaped = $_.Exception.Message -like '*active job marker*' -and $_.Exception.Message -like '*pid=54321*'
    }
    if (-not $BlockedEscaped) {
        throw 'uninstall-bundle.ps1 failed to decode escaped work_dir_name or refuse uninstall without pride-runner.exe'
    }
    Remove-Item -LiteralPath $FakeActiveMarker -Force
    & $UninstallScript -App probe -PrideRoot $PrideRoot -InputRoot $FakeInputRoot
    if (Test-Path -LiteralPath (Join-Path $PrideRoot 'inlineNeurodeskProbe')) {
        throw 'uninstall-bundle.ps1 left inlineNeurodeskProbe behind'
    }
    if (Test-Path -LiteralPath (Join-Path $PrideRoot (Join-Path 'packageconfiguration' 'Probe.xml'))) {
        throw 'uninstall-bundle.ps1 left packageconfiguration/Probe.xml behind'
    }

    # 6. build-bundle.ps1 must have zero hardcoded GitHub release download URLs (all archive URLs
    #    and archive SHA-256 pins live exclusively in apps/<app>/app.toml).
    $BuildScriptText = Get-Content -LiteralPath $BuildScript -Raw -Encoding UTF8
    if ($BuildScriptText -match 'releases/download') {
        throw "scripts/build-bundle.ps1 must not hardcode GitHub releases/download URLs; read them from validate-manifest --json"
    }

    # 7. -ShowPins must resolve single-source pins, layouts, and [packaging] flags dynamically from app.toml
    #    for both existing and newly onboarded apps (degibbs, dwidenoise, brain-extraction, musclemap, tumour-report, bison).
    $Utf8NoBom = New-Object 'System.Text.UTF8Encoding' $false
    foreach ($CheckApp in @('totalsegmentator', 'degibbs', 'dwidenoise', 'brain-extraction', 'musclemap', 'tumour-report', 'bison')) {
        $AppManifestPath = Join-Path $RepoRoot (Join-Path 'apps' (Join-Path $CheckApp 'app.toml'))
        $AppManifest = (& $RunnerFull validate-manifest --manifest $AppManifestPath --json | Out-String) | ConvertFrom-Json
        $AppCli = @($AppManifest.assets | Where-Object { $_.id -eq $AppManifest.webapp.cli_asset_id })[0]
        $AppD2n = @($AppManifest.assets | Where-Object { $_.id -eq $AppManifest.webapp.dcm2niix_asset_id })[0]
        $AppPins = (& $BuildScript -App $CheckApp -RunnerExe $RunnerFull -ShowPins | Out-String) | ConvertFrom-Json
        if ($AppPins.install_dir -ne $AppManifest.pride.install_dir `
            -or $AppPins.layout -ne $AppManifest.webapp.archive_layout `
            -or $AppPins.app_zip_url -ne $AppCli.source_url `
            -or $AppPins.app_zip_sha256 -ne $AppCli.archive_sha256.ToUpperInvariant() `
            -or $AppPins.dcm2niix_zip_url -ne $AppD2n.source_url `
            -or $AppPins.dcm2niix_zip_sha256 -ne $AppD2n.archive_sha256.ToUpperInvariant() `
            -or [bool]$AppPins.requires_vc_runtime -ne [bool]$AppManifest.packaging.requires_vc_runtime `
            -or [bool]$AppPins.disallow_native_libs -ne [bool]$AppManifest.packaging.disallow_native_libs) {
            throw "Unexpected $CheckApp -ShowPins output: $($AppPins | ConvertTo-Json -Compress)"
        }
    }
    $TsManifestPath = Join-Path $RepoRoot (Join-Path 'apps' (Join-Path 'totalsegmentator' 'app.toml'))
    $TsManifest = (& $RunnerFull validate-manifest --manifest $TsManifestPath --json | Out-String) | ConvertFrom-Json
    $TsCli = @($TsManifest.assets | Where-Object { $_.id -eq $TsManifest.webapp.cli_asset_id })[0]
    $TsD2n = @($TsManifest.assets | Where-Object { $_.id -eq $TsManifest.webapp.dcm2niix_asset_id })[0]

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

    # 9. qiba-msk full bundle lifecycle: -ShowPins, -ModelLicense enforcement, real tract-onnx
    #    self-check build, verify-bundle.ps1 (models/DOSMA.LICENSE + disallow_native_libs = true),
    #    install-bundle.ps1, and uninstall-bundle.ps1.
    $QibaPins = (& $BuildScript -App qiba-msk -RunnerExe $RunnerFull -ShowPins | Out-String) | ConvertFrom-Json
    if ($QibaPins.install_dir -ne 'inlineQibaMskPride' -or [bool]$QibaPins.requires_vc_runtime -or -not [bool]$QibaPins.disallow_native_libs) {
        throw "Unexpected qiba-msk -ShowPins output: $($QibaPins | ConvertTo-Json -Compress)"
    }
    if (-not $QibaPins.model_url -or $QibaPins.model_url -notmatch '^https://huggingface\.co/neurodeskorg/qiba-msk-dosma/resolve/[0-9a-f]{40}/goyal_sagittal\.onnx$' `
        -or -not $QibaPins.model_sha256 -or $QibaPins.model_sha256 -notmatch '^[0-9A-F]{64}$') {
        throw "Unexpected qiba-msk pinned HF model output in -ShowPins: $($QibaPins | ConvertTo-Json -Compress)"
    }
    $CommittedQibaParity = Get-Content -LiteralPath (Join-Path 'apps' (Join-Path 'qiba-msk' 'PARITY-FIXTURE.json')) -Raw -Encoding UTF8 | ConvertFrom-Json
    if (-not [String]::Equals([string]$CommittedQibaParity.model_sha256, [string]$QibaPins.model_sha256, [StringComparison]::OrdinalIgnoreCase)) {
        throw "Committed apps/qiba-msk/PARITY-FIXTURE.json model_sha256 ($($CommittedQibaParity.model_sha256)) does not match app.toml pin ($($QibaPins.model_sha256))"
    }
    $QibaTestOnnxB64 = 'CAc6mAMKPAoBeAoBdwoBYhIBeSIEQ29udioVCgxrZXJuZWxfc2hhcGVAA0ADoAEHKhEKBHBhZHNAAUABQAFAAaABBxIQdGVzdF9kb3NtYV9nb3lhbCroAQgGCAEIAwgDEAFCAXdK2AEAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAACAPwAAAD8AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAwAAAAAAAAAAAAAAAAAAAAAAqIQgGEAFCAWJKGAAAgD4AACDBAAAAAAAAIMEAACDBAAAAwFobCgF4EhYKFAgBEhAKAggBCgIIAQoCCAgKAggIYhsKAXkSFgoUCAESEAoCCAEKAggGCgIICAoCCAhCAhAL'
    $QibaOnnxPath = Join-Path $Work 'goyal_sagittal.onnx'
    [IO.File]::WriteAllBytes($QibaOnnxPath, [Convert]::FromBase64String($QibaTestOnnxB64))
    $QibaOnnxSha = (Get-FileHash -LiteralPath $QibaOnnxPath -Algorithm SHA256).Hash.ToLowerInvariant()
    $QibaParityPath = Join-Path $Work 'PARITY-FIXTURE.json'
    $QibaParityJson = (@{
        schema_version             = 1
        model_sha256               = $QibaOnnxSha
        status                     = 'passed'
        rust_tract_onnx_verified   = $true
        replay_metrics_present     = $true
        spatial_alignment_verified = $true
        min_cartilage_dice         = 0.995
    } | ConvertTo-Json)
    [IO.File]::WriteAllText($QibaParityPath, $QibaParityJson, $Utf8NoBom)
    $QibaLicensePath = Join-Path $Work 'DOSMA.LICENSE'
    if (Test-Path -LiteralPath '/usr/share/common-licenses/GPL-3' -PathType Leaf) {
        Copy-Item -LiteralPath '/usr/share/common-licenses/GPL-3' -Destination $QibaLicensePath
    }
    else {
        [IO.File]::WriteAllText($QibaLicensePath, "                    GNU GENERAL PUBLIC LICENSE`n                       Version 3, 29 June 2007`n`n  13. Use with the GNU Affero General Public License.`n", $Utf8NoBom)
    }
    $QibaEmptyLicense = Join-Path $Work 'EMPTY.LICENSE'
    [IO.File]::WriteAllText($QibaEmptyLicense, '', $Utf8NoBom)
    $QibaBadLicenses = @(
        @{ Name = 'BOGUS-V30.LICENSE'; Text = "GNU GENERAL PUBLIC LICENSE`nVersion 30`n" }
        @{ Name = 'BOGUS-NOSPACE.LICENSE'; Text = "GNU GENERAL PUBLIC LICENSE`nVersion 3,29 June 2007`n" }
        @{ Name = 'BOGUS-SPLIT.LICENSE'; Text = "GNU GENERAL PUBLIC LICENSE`nVersion 3,`n29 June 2007`n" }
        @{ Name = 'LGPL.LICENSE'; Text = "GNU LESSER GENERAL PUBLIC LICENSE`nGNU GENERAL PUBLIC LICENSE`nVersion 3, 29 June 2007`n" }
        @{ Name = 'AGPL.LICENSE'; Text = "GNU AFFERO GENERAL PUBLIC LICENSE`nGNU GENERAL PUBLIC LICENSE`nVersion 3, 29 June 2007`n" }
    )

    $QibaOut = Join-Path $Work 'qiba-bundle'
    $RejectedMissingLic = $false
    try {
        & $BuildScript -App qiba-msk -OutDir $QibaOut -RunnerExe $RunnerFull -ModelPath $QibaOnnxPath -ModelSha256 $QibaOnnxSha -ParityFixture $QibaParityPath -SkipRamCheck
    }
    catch {
        $RejectedMissingLic = $_.Exception.Message -like '*-App qiba-msk requires -ModelLicense*'
    }
    if (-not $RejectedMissingLic -or (Test-Path -LiteralPath $QibaOut)) {
        throw 'build-bundle.ps1 failed to reject qiba-msk build without -ModelLicense'
    }

    $RejectedEmptyLic = $false
    try {
        & $BuildScript -App qiba-msk -OutDir $QibaOut -RunnerExe $RunnerFull -ModelPath $QibaOnnxPath -ModelSha256 $QibaOnnxSha -ModelLicense $QibaEmptyLicense -ParityFixture $QibaParityPath -SkipRamCheck
    }
    catch {
        $RejectedEmptyLic = $_.Exception.Message -like '*DOSMA model license file must not be empty*'
    }
    if (-not $RejectedEmptyLic -or (Test-Path -LiteralPath $QibaOut)) {
        throw 'build-bundle.ps1 failed to reject qiba-msk build with empty -ModelLicense'
    }

    foreach ($BadLicCase in $QibaBadLicenses) {
        $BadLicPath = Join-Path $Work $BadLicCase.Name
        [IO.File]::WriteAllText($BadLicPath, $BadLicCase.Text, $Utf8NoBom)
        $RejectedBadLic = $false
        try {
            & $BuildScript -App qiba-msk -OutDir $QibaOut -RunnerExe $RunnerFull -ModelPath $QibaOnnxPath -ModelSha256 $QibaOnnxSha -ModelLicense $BadLicPath -ParityFixture $QibaParityPath -SkipRamCheck
        }
        catch {
            $RejectedBadLic = $_.Exception.Message -like '*GNU General Public License Version 3*'
        }
        if (-not $RejectedBadLic -or (Test-Path -LiteralPath $QibaOut)) {
            throw "build-bundle.ps1 failed to reject qiba-msk build with invalid -ModelLicense $($BadLicCase.Name)"
        }
    }

    $QibaBadParityPath = Join-Path $Work 'BAD-PARITY-FIXTURE.json'
    [IO.File]::WriteAllText($QibaBadParityPath, (@{
        schema_version             = 1
        model_sha256               = $QibaOnnxSha
        status                     = 'passed'
        rust_tract_onnx_verified   = $true
        replay_metrics_present     = $false
        spatial_alignment_verified = $true
        min_cartilage_dice         = 0.995
    } | ConvertTo-Json), $Utf8NoBom)
    $RejectedNoReplayParity = $false
    try {
        & $BuildScript -App qiba-msk -OutDir $QibaOut -RunnerExe $RunnerFull -ModelPath $QibaOnnxPath -ModelSha256 $QibaOnnxSha -ModelLicense $QibaLicensePath -ParityFixture $QibaBadParityPath -SkipRamCheck
    }
    catch {
        $RejectedNoReplayParity = $_.Exception.Message -like '*replay_metrics_present = true*'
    }
    if (-not $RejectedNoReplayParity -or (Test-Path -LiteralPath $QibaOut)) {
        throw 'build-bundle.ps1 failed to reject parity fixture with replay_metrics_present = false'
    }

    & $BuildScript -App qiba-msk -OutDir $QibaOut -RunnerExe $RunnerFull -ModelPath $QibaOnnxPath -ModelSha256 $QibaOnnxSha -ModelLicense $QibaLicensePath -ParityFixture $QibaParityPath -SkipRamCheck
    & $VerifyScript -Bundle $QibaOut
    if (-not (Test-Path -LiteralPath (Join-Path $QibaOut (Join-Path 'inlineQibaMskPride' (Join-Path 'models' 'DOSMA.LICENSE'))) -PathType Leaf)) {
        throw 'Expected models/DOSMA.LICENSE inside staged qiba-msk bundle'
    }
    $StagedQibaToml = Get-Content -LiteralPath (Join-Path $QibaOut (Join-Path 'inlineQibaMskPride' 'app.toml')) -Raw -Encoding UTF8
    if ($StagedQibaToml -match '(?m)^\s*(?:source_url|archive_sha256)\s*=') {
        throw 'Local -ModelPath override must strip stale upstream source_url/archive_sha256 from staged qiba-msk app.toml'
    }

    # Verify local -ModelPath override also strips single-quoted TOML values with `[bracket]`
    # comments, never touches a preceding [[assets]] table's file_sha256, and never misreads
    # fake `id = ...` or `source_url = ...` lines inside multiline `license = """..."""` strings.
    $QibaLicHash = (Get-FileHash -LiteralPath $QibaLicensePath -Algorithm SHA256).Hash.ToLowerInvariant()
    $QibaSingleQuoteManifest = Join-Path $Work 'qiba-single-quote.toml'
    $PreAssetBlock = @"
[[assets]]
id = "dosma-license"
relative_path = "models/DOSMA.LICENSE"
file_sha256 = "$QibaLicHash" # [license pin]
license = """
GPL-3.0-only
id = "dosma-goyal-sagittal-onnx"
"""

[[assets]]
"@
    $MultilineModelLicense = @"
license = """
GPL-3.0-only (models/DOSMA.LICENSE)
source_url = "keep-literal-in-license"
"""
"@
    $SingleQuoteToml = (Get-Content -LiteralPath (Join-Path 'apps' (Join-Path 'qiba-msk' 'app.toml')) -Raw -Encoding UTF8) `
        -replace 'file_sha256\s*=\s*"([^"]*)"', "file_sha256 = '`$1' # [upstream pin]" `
        -replace 'archive_sha256\s*=\s*"([^"]*)"', "archive_sha256 = '`$1' # [archive]" `
        -replace 'source_url\s*=\s*"([^"]*)"', "source_url = '`$1' # [hf]" `
        -replace '(?m)^license\s*=\s*"[^"]*"', $MultilineModelLicense `
        -replace '(?m)^\[\[assets\]\]', $PreAssetBlock
    [IO.File]::WriteAllText($QibaSingleQuoteManifest, $SingleQuoteToml, $Utf8NoBom)
    $QibaSqOut = Join-Path $Work 'qiba-sq-bundle'
    & $BuildScript -App qiba-msk -ManifestPath $QibaSingleQuoteManifest -OutDir $QibaSqOut -RunnerExe $RunnerFull -ModelPath $QibaOnnxPath -ModelSha256 $QibaOnnxSha -ModelLicense $QibaLicensePath -ParityFixture $QibaParityPath -SkipRamCheck
    & $VerifyScript -Bundle $QibaSqOut
    $StagedSqJson = (& $RunnerFull validate-manifest --manifest (Join-Path $QibaSqOut (Join-Path 'inlineQibaMskPride' 'app.toml')) --json | Out-String) | ConvertFrom-Json
    $StagedSqLic = @($StagedSqJson.assets | Where-Object { $_.id -eq 'dosma-license' })[0]
    $StagedSqAsset = @($StagedSqJson.assets | Where-Object { $_.id -eq 'dosma-goyal-sagittal-onnx' })[0]
    if ($StagedSqLic.file_sha256 -ne $QibaLicHash) {
        throw "Local -ModelPath override corrupted preceding [[assets]] entry: $($StagedSqLic | ConvertTo-Json -Compress)"
    }
    if ($StagedSqAsset.file_sha256 -ne $QibaOnnxSha -or $null -ne $StagedSqAsset.source_url -or $null -ne $StagedSqAsset.archive_sha256) {
        throw "Single-quoted TOML -ModelPath override retained stale provenance: $($StagedSqAsset | ConvertTo-Json -Compress)"
    }
    if (-not ([string]$StagedSqAsset.license).Contains('source_url = "keep-literal-in-license"')) {
        throw "Local -ModelPath override corrupted multiline license string: $($StagedSqAsset.license)"
    }

    $QibaPrideRoot = Join-Path $Work 'qiba-pride-root'
    $QibaInputRoot = Join-Path $Work 'qiba-input-root'
    [void][IO.Directory]::CreateDirectory($QibaPrideRoot)
    [void][IO.Directory]::CreateDirectory($QibaInputRoot)
    & $InstallScript -Bundle $QibaOut -PrideRoot $QibaPrideRoot -SkipRamCheck
    if (-not (Test-Path -LiteralPath (Join-Path $QibaPrideRoot (Join-Path 'inlineQibaMskPride' 'app.toml')) -PathType Leaf)) {
        throw 'install-bundle.ps1 failed to install inlineQibaMskPride'
    }
    if (-not (Test-Path -LiteralPath (Join-Path $QibaPrideRoot (Join-Path 'packageconfiguration' 'QIBA_MSK.xml')) -PathType Leaf)) {
        throw 'install-bundle.ps1 failed to install QIBA_MSK.xml'
    }
    & $UninstallScript -App qiba-msk -PrideRoot $QibaPrideRoot -InputRoot $QibaInputRoot
    if (Test-Path -LiteralPath (Join-Path $QibaPrideRoot 'inlineQibaMskPride')) {
        throw 'uninstall-bundle.ps1 left inlineQibaMskPride behind'
    }
    if (Test-Path -LiteralPath (Join-Path $QibaPrideRoot (Join-Path 'packageconfiguration' 'QIBA_MSK.xml'))) {
        throw 'uninstall-bundle.ps1 left packageconfiguration/QIBA_MSK.xml behind'
    }

    Write-Host 'All bundle-script containment, single-source pin, qiba-msk, and installer regression checks passed.'
}
finally {
    Pop-Location -ErrorAction SilentlyContinue
    if (Test-Path -LiteralPath $Work) {
        Remove-Item -LiteralPath $Work -Recurse -Force
    }
}
