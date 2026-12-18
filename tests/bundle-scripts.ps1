param(
    [string]$RunnerExe = "target/debug/pride-runner"
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$RepoRoot = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).Path
$BuildScript = Join-Path $RepoRoot (Join-Path 'scripts' 'build-bundle.ps1')
$VerifyScript = Join-Path $RepoRoot (Join-Path 'scripts' 'verify-bundle.ps1')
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
    $InstallScript = Join-Path $RepoRoot (Join-Path 'scripts' 'install-bundle.ps1')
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
    $UninstallScript = Join-Path $RepoRoot (Join-Path 'scripts' 'uninstall-bundle.ps1')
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

    # 7. -ShowPins must resolve single-source pins, layouts, and [packaging] flags dynamically from a
    #    declarative webapp manifest passed via -ManifestPath (declarative webapp manifests are no longer
    #    duplicated under apps/; synthetic fixtures live under crates/pride-runner/test-fixtures/webapp-manifests/).
    $Utf8NoBom = New-Object 'System.Text.UTF8Encoding' $false
    $FixtureDir = Join-Path $RepoRoot (Join-Path 'crates' (Join-Path 'pride-runner' (Join-Path 'test-fixtures' 'webapp-manifests')))
    $Dcm2niixUrl = 'https://github.com/rordenlab/dcm2niix/releases/download/v1.0.20261029/dcm2niix_win.zip'
    $Dcm2niixSha = '11111111' * 8
    function New-PinnedFixtureManifest {
        param([string]$AppName, [string]$CliSha)
        $BasePath = Join-Path $FixtureDir "$AppName.toml"
        $Raw = Get-Content -LiteralPath $BasePath -Raw -Encoding UTF8
        $CliUrl = "https://github.com/neurodesk/webapps/releases/download/$AppName-v0.1.20261119/$AppName-0.1.20261119-windows-x64.zip"
        $Raw = [regex]::Replace(
            $Raw,
            '(?m)(^id\s*=\s*"[^"]+-cli"\r?\n)',
            "`$1source_url = `"$CliUrl`"`narchive_sha256 = `"$CliSha`"`n"
        )
        $Raw = [regex]::Replace(
            $Raw,
            '(?m)(^id\s*=\s*"dcm2niix"\r?\n)',
            "`$1source_url = `"$Dcm2niixUrl`"`narchive_sha256 = `"$Dcm2niixSha`"`n"
        )
        $OutPath = Join-Path $Work "pinned-$AppName-app.toml"
        [IO.File]::WriteAllText($OutPath, $Raw, $Utf8NoBom)
        return $OutPath
    }

    foreach ($CheckApp in @('totalsegmentator', 'degibbs', 'dwidenoise', 'brain-extraction', 'musclemap', 'tumour-report', 'bison')) {
        $AppManifestPath = New-PinnedFixtureManifest -AppName $CheckApp -CliSha ('22222222' * 8)
        $AppManifest = (& $RunnerFull validate-manifest --manifest $AppManifestPath --json | Out-String) | ConvertFrom-Json
        $AppCli = @($AppManifest.assets | Where-Object { $_.id -eq $AppManifest.webapp.cli_asset_id })[0]
        $AppD2n = @($AppManifest.assets | Where-Object { $_.id -eq $AppManifest.webapp.dcm2niix_asset_id })[0]
        $AppPins = (& $BuildScript -App $CheckApp -RunnerExe $RunnerFull -ManifestPath $AppManifestPath -ShowPins | Out-String) | ConvertFrom-Json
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
    $TsManifestPath = New-PinnedFixtureManifest -AppName 'totalsegmentator' -CliSha ('33333333' * 8)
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

    $SynthSrManifestPath = New-PinnedFixtureManifest -AppName 'synthsr' -CliSha ('44444444' * 8)
    $SynthSrPins = (& $BuildScript -App synthsr -RunnerExe $RunnerFull -ManifestPath $SynthSrManifestPath -ShowPins | Out-String) | ConvertFrom-Json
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

    # 10. Site health audit (`scripts/audit-site.ps1`): healthy multi-app site, active/inactive
    #     workspace accounting, -JsonOut confinement & no-overwrite, explicit -InputRoot & symlink
    #     rejection, foreign & 0-byte XML tolerance, non-launchable runner isolation, lifecycle lock
    #     coordination, zero-exec tampered package detection, XML drift, and orphan Neurodesk XML.
    $AuditScript = Join-Path $RepoRoot (Join-Path 'scripts' 'audit-site.ps1')
    & $InstallScript -Bundle $ValidBundle -PrideRoot $QibaPrideRoot -SkipRamCheck
    $ActiveJobDir = Join-Path $QibaInputRoot (Join-Path 'job-active-01' 'probe-work')
    $InactiveJobDir = Join-Path $QibaInputRoot (Join-Path 'job-done-02' 'probe-work')
    [void][IO.Directory]::CreateDirectory($ActiveJobDir)
    [void][IO.Directory]::CreateDirectory($InactiveJobDir)
    [IO.File]::WriteAllText((Join-Path $ActiveJobDir '.pride-job-active'), "pid=9999`n", $Utf8NoBom)
    [IO.File]::WriteAllText((Join-Path $InactiveJobDir 'job-summary.json'), "{}`n", $Utf8NoBom)

    # Foreign third-party XML (e.g. PhilipsDemo.xml) and a 0-byte XML must not break audit or uninstall.
    $ForeignXmlPath = Join-Path $QibaPrideRoot (Join-Path 'packageconfiguration' 'PhilipsDemo.xml')
    $ZeroByteXmlPath = Join-Path $QibaPrideRoot (Join-Path 'packageconfiguration' 'Empty.xml')
    [IO.File]::WriteAllText($ForeignXmlPath, "<Package><CommandLine>C:\Philips\demo.exe</CommandLine></Package>`n", $Utf8NoBom)
    [IO.File]::WriteAllText($ZeroByteXmlPath, '', $Utf8NoBom)

    $AuditJsonPath = Join-Path $Work 'site-audit.json'
    $AuditRaw = (& $AuditScript -PrideRoot $QibaPrideRoot -InputRoot $QibaInputRoot -SkipRamCheck -Json -JsonOut $AuditJsonPath | Out-String)
    if ($LASTEXITCODE -ne 0) {
        throw "audit-site.ps1 failed on healthy 2-app site (exit $LASTEXITCODE): $AuditRaw"
    }
    $AuditObj = $AuditRaw | ConvertFrom-Json
    if ($AuditObj.status -ne 'healthy' -or [int]$AuditObj.installed_count -ne 2 -or [int]$AuditObj.healthy_count -ne 2) {
        throw "Unexpected healthy audit-site.ps1 report: $AuditRaw"
    }
    if (-not ($AuditObj.foreign_xmls -contains 'PhilipsDemo.xml') -or -not ($AuditObj.foreign_xmls -contains 'Empty.xml') -or @($AuditObj.orphan_xmls).Count -ne 0) {
        throw "Expected PhilipsDemo.xml and Empty.xml in foreign_xmls without failing audit: $AuditRaw"
    }
    if (-not (Test-Path -LiteralPath $AuditJsonPath -PathType Leaf)) {
        throw 'audit-site.ps1 failed to write -JsonOut file'
    }
    $ProbeAudit = @($AuditObj.packages | Where-Object { $_.app_id -eq 'probe' })[0]
    if ([int]$ProbeAudit.active_jobs -ne 1 -or [int]$ProbeAudit.inactive_work_dirs -ne 1 -or [int64]$ProbeAudit.workspace_bytes -le 0) {
        throw "Unexpected probe workspace accounting in audit-site.ps1: $($ProbeAudit | ConvertTo-Json -Compress)"
    }

    # -JsonOut must refuse paths inside -PrideRoot (never overwriting Probe.xml), inside -InputRoot,
    # and any pre-existing file outside -PrideRoot.
    $ProbeXmlInstalled = Join-Path $QibaPrideRoot (Join-Path 'packageconfiguration' 'Probe.xml')
    $OrigXmlContent = [IO.File]::ReadAllText($ProbeXmlInstalled, [Text.Encoding]::UTF8)
    $RejectedJsonInsidePride = $false
    try {
        & $AuditScript -PrideRoot $QibaPrideRoot -InputRoot $QibaInputRoot -SkipRamCheck -Json -JsonOut $ProbeXmlInstalled | Out-Null
    }
    catch {
        $RejectedJsonInsidePride = $_.Exception.Message -like '*outside -PrideRoot*'
    }
    if (-not $RejectedJsonInsidePride -or ([IO.File]::ReadAllText($ProbeXmlInstalled, [Text.Encoding]::UTF8) -ne $OrigXmlContent)) {
        throw 'audit-site.ps1 failed to refuse -JsonOut inside -PrideRoot without modifying Probe.xml'
    }

    $RejectedJsonInsideInput = $false
    try {
        & $AuditScript -PrideRoot $QibaPrideRoot -InputRoot $QibaInputRoot -SkipRamCheck -Json -JsonOut (Join-Path $QibaInputRoot 'audit.json') | Out-Null
    }
    catch {
        $RejectedJsonInsideInput = $_.Exception.Message -like '*outside -InputRoot*'
    }
    if (-not $RejectedJsonInsideInput) {
        throw 'audit-site.ps1 failed to refuse -JsonOut inside -InputRoot'
    }

    $OrigAuditJson = [IO.File]::ReadAllText($AuditJsonPath, [Text.Encoding]::UTF8)
    $RejectedJsonOverwrite = $false
    try {
        & $AuditScript -PrideRoot $QibaPrideRoot -InputRoot $QibaInputRoot -SkipRamCheck -Json -JsonOut $AuditJsonPath | Out-Null
    }
    catch {
        $RejectedJsonOverwrite = $_.Exception.Message -like '*Refusing to overwrite existing -JsonOut*'
    }
    if (-not $RejectedJsonOverwrite -or ([IO.File]::ReadAllText($AuditJsonPath, [Text.Encoding]::UTF8) -ne $OrigAuditJson)) {
        throw 'audit-site.ps1 failed to refuse overwriting existing -JsonOut file'
    }

    # On Windows, a subst drive alias targeting -PrideRoot or -InputRoot (including non-existent
    # subdirectories) must still be caught by canonical NT path confinement.
    if (-not $RunningOnLinux) {
        $FreeDrive = $null
        foreach ($CandLetter in @('Z', 'Y', 'X', 'W', 'V', 'U', 'T')) {
            if (-not (Test-Path -LiteralPath "${CandLetter}:\")) {
                $FreeDrive = $CandLetter
                break
            }
        }
        if ($null -ne $FreeDrive) {
            & subst "${FreeDrive}:" $QibaPrideRoot | Out-Null
            if ($LASTEXITCODE -eq 0) {
                try {
                    foreach ($SubstOut in @("${FreeDrive}:\subst-escape.json", "${FreeDrive}:\newsub\subst-escape.json")) {
                        $RejectedSubst = $false
                        try {
                            & $AuditScript -PrideRoot $QibaPrideRoot -InputRoot $QibaInputRoot -SkipRamCheck -Json -JsonOut $SubstOut | Out-Null
                        }
                        catch {
                            $RejectedSubst = $_.Exception.Message -like '*outside -PrideRoot*'
                        }
                        if (-not $RejectedSubst -or (Test-Path -LiteralPath (Join-Path $QibaPrideRoot 'newsub')) -or (Test-Path -LiteralPath (Join-Path $QibaPrideRoot 'subst-escape.json'))) {
                            throw "audit-site.ps1 failed to block subst-aliased -JsonOut path: $SubstOut"
                        }
                    }
                }
                finally {
                    & subst "${FreeDrive}:" /D | Out-Null
                }
            }

            # Also verify an absent default Windows input root (`G:\Pride\PrideInternalInputseries`)
            # cannot be written into through a second subst alias when G: is free on the test host.
            if (-not (Test-Path -LiteralPath 'G:\')) {
                $FakeGTarget = Join-Path $Work 'fake-g-drive'
                [void][IO.Directory]::CreateDirectory($FakeGTarget)
                & subst 'G:' $FakeGTarget | Out-Null
                if ($LASTEXITCODE -eq 0) {
                    try {
                        & subst "${FreeDrive}:" $FakeGTarget | Out-Null
                        if ($LASTEXITCODE -eq 0) {
                            try {
                                $AliasedDefaultOut = "${FreeDrive}:\Pride\PrideInternalInputseries\escape.json"
                                $RejectedDefaultSubst = $false
                                try {
                                    & $AuditScript -PrideRoot $QibaPrideRoot -SkipRamCheck -Json -JsonOut $AliasedDefaultOut | Out-Null
                                }
                                catch {
                                    $RejectedDefaultSubst = $_.Exception.Message -like '*outside -InputRoot*'
                                }
                                if (-not $RejectedDefaultSubst -or (Test-Path -LiteralPath (Join-Path $FakeGTarget 'Pride'))) {
                                    throw "audit-site.ps1 failed to block subst-aliased write into absent default G: input root: $AliasedDefaultOut"
                                }
                            }
                            finally {
                                & subst "${FreeDrive}:" /D | Out-Null
                            }
                        }
                    }
                    finally {
                        & subst 'G:' /D | Out-Null
                    }
                }
            }
        }
    }

    # Failed -JsonOut write must still emit the stdout JSON report cleanly (never throwing) and
    # exit non-zero. Test cross-platform (parent path is a regular file so CreateDirectory fails on
    # both Windows CI and Linux, including root) plus Linux unwritable-dir and ulimit flush-failure.
    $JsonParentIsFile = Join-Path $Work 'json-parent-is-file'
    [IO.File]::WriteAllText($JsonParentIsFile, 'not-a-directory', $Utf8NoBom)
    $ImpossibleJsonOut = Join-Path $JsonParentIsFile 'report.json'
    try {
        $FileParentJsonRaw = (& $AuditScript -PrideRoot $QibaPrideRoot -InputRoot $QibaInputRoot -SkipRamCheck -Json -JsonOut $ImpossibleJsonOut 2>$null | Out-String)
        $FileParentJsonExit = $LASTEXITCODE
    }
    catch {
        throw "audit-site.ps1 threw instead of preserving stdout JSON on -JsonOut CreateDirectory failure: $_"
    }
    if ($FileParentJsonExit -eq 0) {
        throw 'audit-site.ps1 unexpectedly exited 0 when -JsonOut parent was a regular file'
    }
    $FileParentJsonObj = $FileParentJsonRaw | ConvertFrom-Json
    if ($FileParentJsonObj.status -ne 'healthy' -or [int]$FileParentJsonObj.installed_count -ne 2) {
        throw "audit-site.ps1 failed to preserve stdout JSON when -JsonOut parent was a file: $FileParentJsonRaw"
    }

    if ($RunningOnLinux -and (& /usr/bin/id -u) -ne '0') {
        $UnwritableOutDir = Join-Path $Work 'unwritable-json-out'
        [void][IO.Directory]::CreateDirectory($UnwritableOutDir)
        $UnwritableJsonFile = Join-Path $UnwritableOutDir 'report.json'
        try {
            & /bin/chmod 555 $UnwritableOutDir
            try {
                $UnwJsonRaw = (& $AuditScript -PrideRoot $QibaPrideRoot -InputRoot $QibaInputRoot -SkipRamCheck -Json -JsonOut $UnwritableJsonFile 2>$null | Out-String)
                $UnwJsonExit = $LASTEXITCODE
            }
            catch {
                throw "audit-site.ps1 threw instead of preserving stdout JSON on unwritable -JsonOut dir: $_"
            }
            if ($UnwJsonExit -eq 0) {
                throw 'audit-site.ps1 unexpectedly exited 0 when -JsonOut write failed'
            }
            $UnwJsonObj = $UnwJsonRaw | ConvertFrom-Json
            if ($UnwJsonObj.status -ne 'healthy' -or [int]$UnwJsonObj.installed_count -ne 2 -or (Test-Path -LiteralPath $UnwritableJsonFile)) {
                throw "audit-site.ps1 failed to preserve stdout JSON when -JsonOut write failed: $UnwJsonRaw"
            }
        }
        finally {
            & /bin/chmod 755 $UnwritableOutDir
        }
    }

    # Buffered flush/dispose failure (EFBIG via ulimit -f 0 on Linux) must be caught cleanly,
    # preserve stdout JSON, write the structured ERROR message to stderr, clean up the partial file,
    # and exit 1 without an unhandled PowerShell exception.
    if ($RunningOnLinux) {
        $FlushFailJson = Join-Path $Work 'flush-fail-report.json'
        $PwshExe = (Get-Process -Id $PID).Path
        $FlushPsi = New-Object System.Diagnostics.ProcessStartInfo
        $FlushPsi.FileName = '/bin/sh'
        $FlushPsi.UseShellExecute = $false
        $FlushPsi.RedirectStandardOutput = $true
        $FlushPsi.RedirectStandardError = $true
        foreach ($Arg in @('-c', 'trap "" XFSZ && ulimit -f 0 && exec "$@"', 'sh', $PwshExe, '-NoProfile', '-File', $AuditScript, '-PrideRoot', $QibaPrideRoot, '-InputRoot', $QibaInputRoot, '-SkipRamCheck', '-Json', '-JsonOut', $FlushFailJson)) {
            [void]$FlushPsi.ArgumentList.Add($Arg)
        }
        $FlushProc = [System.Diagnostics.Process]::Start($FlushPsi)
        try {
            $FlushOutTask = $FlushProc.StandardOutput.ReadToEndAsync()
            $FlushErrTask = $FlushProc.StandardError.ReadToEndAsync()
            $FlushProc.WaitForExit()
            $FlushOut = $FlushOutTask.GetAwaiter().GetResult()
            $FlushErr = $FlushErrTask.GetAwaiter().GetResult()
            $FlushExit = [int]$FlushProc.ExitCode
        }
        finally {
            $FlushProc.Dispose()
        }
        if ($FlushExit -ne 1) {
            throw "Expected exit 1 on buffered -JsonOut flush failure, got $FlushExit (stderr: $FlushErr)"
        }
        if ($FlushErr -notlike '*ERROR: Failed to write -JsonOut*') {
            throw "Expected structured -JsonOut write error on stderr during flush failure, got: $FlushErr"
        }
        $FlushObj = $FlushOut | ConvertFrom-Json
        if ($FlushObj.status -ne 'healthy' -or [int]$FlushObj.installed_count -ne 2) {
            throw "audit-site.ps1 failed to preserve stdout JSON on flush failure: $FlushOut"
        }
        if (Test-Path -LiteralPath $FlushFailJson) {
            throw 'audit-site.ps1 left a partial/zero-byte -JsonOut file behind after flush failure'
        }
    }

    # Explicit -InputRoot and -JsonOut must fail closed on blank/whitespace values, missing paths,
    # dangling symlinks, and symlinks to files.
    $RejectedBlankInput = $false
    try {
        & $AuditScript -PrideRoot $QibaPrideRoot -InputRoot '   ' -SkipRamCheck -Json | Out-Null
    }
    catch {
        $RejectedBlankInput = $_.Exception.Message -like '*-InputRoot must not be empty*'
    }
    if (-not $RejectedBlankInput) {
        throw 'audit-site.ps1 failed to reject explicitly blank/whitespace -InputRoot'
    }

    $RejectedBlankJsonOut = $false
    try {
        & $AuditScript -PrideRoot $QibaPrideRoot -InputRoot $QibaInputRoot -JsonOut '   ' -SkipRamCheck -Json | Out-Null
    }
    catch {
        $RejectedBlankJsonOut = $_.Exception.Message -like '*-JsonOut must not be empty*'
    }
    if (-not $RejectedBlankJsonOut) {
        throw 'audit-site.ps1 failed to reject explicitly blank/whitespace -JsonOut'
    }

    $RejectedMissingInput = $false
    try {
        & $AuditScript -PrideRoot $QibaPrideRoot -InputRoot (Join-Path $Work 'missing-input-root') -SkipRamCheck -Json | Out-Null
    }
    catch {
        $RejectedMissingInput = $_.Exception.Message -like '*input root*'
    }
    if (-not $RejectedMissingInput) {
        throw 'audit-site.ps1 failed to reject missing explicit -InputRoot'
    }

    $DanglingInputLink = Join-Path $Work 'dangling-input-link'
    $FileInputTarget = Join-Path $Work 'regular-file-target.txt'
    $FileInputLink = Join-Path $Work 'file-input-link'
    [IO.File]::WriteAllText($FileInputTarget, 'not-a-dir', $Utf8NoBom)
    $SymlinkCreated = $true
    try {
        $null = New-Item -ItemType SymbolicLink -Path $DanglingInputLink -Target (Join-Path $Work 'nonexistent-target')
        $null = New-Item -ItemType SymbolicLink -Path $FileInputLink -Target $FileInputTarget
    }
    catch {
        $SymlinkCreated = $false
    }
    if ($SymlinkCreated) {
        foreach ($BadLink in @($DanglingInputLink, $FileInputLink)) {
            $RejectedBadLink = $false
            try {
                & $AuditScript -PrideRoot $QibaPrideRoot -InputRoot $BadLink -SkipRamCheck -Json | Out-Null
            }
            catch {
                $RejectedBadLink = $_.Exception.Message -like '*symbolic link or junction*'
            }
            if (-not $RejectedBadLink) {
                throw "audit-site.ps1 failed to reject symlinked -InputRoot: $BadLink"
            }
        }
    }

    # Held exclusive lifecycle lock must cleanly report lifecycle operation in progress (exit 1, valid JSON).
    $LifecycleLockPath = Join-Path $QibaPrideRoot '.pride-lifecycle.lock'
    $ExLock = [IO.File]::Open($LifecycleLockPath, [IO.FileMode]::OpenOrCreate, [IO.FileAccess]::ReadWrite, [IO.FileShare]::None)
    try {
        $ErrorActionPreference = 'Continue'
        $LockedRaw = (& $AuditScript -PrideRoot $QibaPrideRoot -InputRoot $QibaInputRoot -SkipRamCheck -Json | Out-String)
        $LockedExit = $LASTEXITCODE
        $ErrorActionPreference = 'Stop'
    }
    finally {
        $ExLock.Dispose()
    }
    if ($LockedExit -eq 0) {
        throw 'audit-site.ps1 succeeded despite held exclusive .pride-lifecycle.lock'
    }
    $LockedObj = $LockedRaw | ConvertFrom-Json
    if ($LockedObj.status -ne 'unhealthy' -or -not (@($LockedObj.site_errors) -join ' ' -like '*Lifecycle operation in progress*')) {
        throw "Unexpected lifecycle-locked audit-site.ps1 report: $LockedRaw"
    }

    # Even when .pride-lifecycle.lock is initially ABSENT, audit-site.ps1 must initialize it and
    # hold the shared read lock across all runner invocations (blocking concurrent exclusive locks).
    if ($RunningOnLinux -and $null -ne (Get-Command flock -ErrorAction SilentlyContinue)) {
        Remove-Item -LiteralPath $LifecycleLockPath -Force
        $LockProbeDir = Join-Path $QibaPrideRoot 'zzLockProbe'
        $LockAttemptFile = Join-Path $Work 'lock-probe-result.txt'
        [void][IO.Directory]::CreateDirectory($LockProbeDir)
        try {
            $LpToml = Join-Path $LockProbeDir 'app.toml'
            $LpRunner = Join-Path $LockProbeDir 'pride-runner.exe'
            [IO.File]::WriteAllText($LpToml, "id = `"lockprobe`"`n", $Utf8NoBom)
            $LpScript = "#!/bin/sh`nif flock -n -x '$LifecycleLockPath' true 2>/dev/null; then`n  echo ACQUIRED > '$LockAttemptFile'`nelse`n  echo BLOCKED > '$LockAttemptFile'`nfi`nexit 1`n"
            [IO.File]::WriteAllText($LpRunner, $LpScript, $Utf8NoBom)
            & /bin/chmod +x $LpRunner
            $LpTomlHash = (Get-FileHash -LiteralPath $LpToml -Algorithm SHA256).Hash.ToLowerInvariant()
            $LpRunnerHash = (Get-FileHash -LiteralPath $LpRunner -Algorithm SHA256).Hash.ToLowerInvariant()
            $LpManifest = "Neurodesk PRIDE Package Integrity Manifest`n`nSHA-256  path`n$LpTomlHash  app.toml`n$LpRunnerHash  pride-runner.exe`n"
            [IO.File]::WriteAllText((Join-Path $LockProbeDir 'PACKAGE-MANIFEST.txt'), $LpManifest, $Utf8NoBom)

            $ErrorActionPreference = 'Continue'
            $null = (& $AuditScript -PrideRoot $QibaPrideRoot -InputRoot $QibaInputRoot -SkipRamCheck -Json | Out-String)
            $ErrorActionPreference = 'Stop'
            if (-not (Test-Path -LiteralPath $LifecycleLockPath -PathType Leaf)) {
                throw 'audit-site.ps1 failed to initialize absent .pride-lifecycle.lock'
            }
            if (-not (Test-Path -LiteralPath $LockAttemptFile -PathType Leaf)) {
                throw 'lock-probe runner was not executed'
            }
            $AttemptResult = ([IO.File]::ReadAllText($LockAttemptFile, [Text.Encoding]::UTF8)).Trim()
            if ($AttemptResult -ne 'BLOCKED') {
                throw "Exclusive lock was NOT blocked during runner execution when .pride-lifecycle.lock was initially absent (got: $AttemptResult)"
            }
        }
        finally {
            if (Test-Path -LiteralPath $LockProbeDir) {
                Remove-Item -LiteralPath $LockProbeDir -Recurse -Force
            }
            if (Test-Path -LiteralPath $LockAttemptFile) {
                Remove-Item -LiteralPath $LockAttemptFile -Force
            }
        }
    }

    # Unreadable subdirectory or file inside one package must produce structured unhealthy JSON for
    # that package without crashing or hiding the healthy status of other installed packages.
    if ($RunningOnLinux -and (& /usr/bin/id -u) -ne '0') {
        $UnreadableSubDir = Join-Path $QibaPrideRoot (Join-Path 'inlineNeurodeskProbe' 'zz-unreadable')
        [void][IO.Directory]::CreateDirectory($UnreadableSubDir)
        try {
            & /bin/chmod 000 $UnreadableSubDir
            $ErrorActionPreference = 'Continue'
            $UnrDirRaw = (& $AuditScript -PrideRoot $QibaPrideRoot -InputRoot $QibaInputRoot -SkipRamCheck -Json | Out-String)
            $UnrDirExit = $LASTEXITCODE
            $ErrorActionPreference = 'Stop'
            if ($UnrDirExit -eq 0) {
                throw 'audit-site.ps1 unexpectedly succeeded with unreadable package subdirectory'
            }
            $UnrDirObj = $UnrDirRaw | ConvertFrom-Json
            $UnrDirProbe = @($UnrDirObj.packages | Where-Object { $_.install_dir -eq 'inlineNeurodeskProbe' })[0]
            $UnrDirQiba = @($UnrDirObj.packages | Where-Object { $_.app_id -eq 'qiba-msk' })[0]
            if ($UnrDirObj.status -ne 'unhealthy' -or $UnrDirProbe.package_manifest_ok -ne $false -or $UnrDirQiba.status -ne 'healthy') {
                throw "Unexpected unreadable-dir audit-site.ps1 report: $UnrDirRaw"
            }
        }
        finally {
            & /bin/chmod 755 $UnreadableSubDir
            Remove-Item -LiteralPath $UnreadableSubDir -Recurse -Force
        }

        $ProbeLaunchForAcl = Join-Path $QibaPrideRoot (Join-Path 'inlineNeurodeskProbe' 'pride-launch.pl')
        try {
            & /bin/chmod 000 $ProbeLaunchForAcl
            $ErrorActionPreference = 'Continue'
            $UnrFileRaw = (& $AuditScript -PrideRoot $QibaPrideRoot -InputRoot $QibaInputRoot -SkipRamCheck -Json | Out-String)
            $UnrFileExit = $LASTEXITCODE
            $ErrorActionPreference = 'Stop'
            if ($UnrFileExit -eq 0) {
                throw 'audit-site.ps1 unexpectedly succeeded with unreadable package file'
            }
            $UnrFileObj = $UnrFileRaw | ConvertFrom-Json
            $UnrFileProbe = @($UnrFileObj.packages | Where-Object { $_.install_dir -eq 'inlineNeurodeskProbe' })[0]
            $UnrFileQiba = @($UnrFileObj.packages | Where-Object { $_.app_id -eq 'qiba-msk' })[0]
            if ($UnrFileObj.status -ne 'unhealthy' -or $UnrFileProbe.package_manifest_ok -ne $false -or $UnrFileQiba.status -ne 'healthy') {
                throw "Unexpected unreadable-file audit-site.ps1 report: $UnrFileRaw"
            }
        }
        finally {
            & /bin/chmod 644 $ProbeLaunchForAcl
        }
    }

    # Runner whose SHA-256 matches PACKAGE-MANIFEST.txt but cannot execute must produce structured
    # unhealthy JSON with zero state bleed from earlier healthy packages (and no false duplicate_app_ids).
    $ZetaDir = Join-Path $QibaPrideRoot 'zetaBrokenRunner'
    [void][IO.Directory]::CreateDirectory($ZetaDir)
    try {
        $ZetaToml = Join-Path $ZetaDir 'app.toml'
        $ZetaRunner = Join-Path $ZetaDir 'pride-runner.exe'
        [IO.File]::WriteAllText($ZetaToml, "id = `"zeta`"`n", $Utf8NoBom)
        [IO.File]::WriteAllText($ZetaRunner, "not-a-valid-executable`n", $Utf8NoBom)
        $ZetaTomlHash = (Get-FileHash -LiteralPath $ZetaToml -Algorithm SHA256).Hash.ToLowerInvariant()
        $ZetaRunnerHash = (Get-FileHash -LiteralPath $ZetaRunner -Algorithm SHA256).Hash.ToLowerInvariant()
        $ZetaManifestText = "Neurodesk PRIDE Package Integrity Manifest`n`nSHA-256  path`n$ZetaTomlHash  app.toml`n$ZetaRunnerHash  pride-runner.exe`n"
        [IO.File]::WriteAllText((Join-Path $ZetaDir 'PACKAGE-MANIFEST.txt'), $ZetaManifestText, $Utf8NoBom)

        $ErrorActionPreference = 'Continue'
        $ZetaRaw = (& $AuditScript -PrideRoot $QibaPrideRoot -InputRoot $QibaInputRoot -SkipRamCheck -Json | Out-String)
        $ZetaExit = $LASTEXITCODE
        $ErrorActionPreference = 'Stop'
        if ($ZetaExit -eq 0) {
            throw 'audit-site.ps1 unexpectedly succeeded with non-executable runner package'
        }
        $ZetaObj = $ZetaRaw | ConvertFrom-Json
        $ZetaPkg = @($ZetaObj.packages | Where-Object { $_.install_dir -eq 'zetaBrokenRunner' })[0]
        if ($ZetaObj.status -ne 'unhealthy' `
            -or $null -ne $ZetaPkg.app_id `
            -or $ZetaPkg.package_manifest_ok -ne $true `
            -or $ZetaPkg.manifest_ok -ne $false `
            -or $ZetaPkg.xml_ok -ne $false `
            -or $ZetaPkg.self_check_ok -ne $false `
            -or @($ZetaObj.duplicate_app_ids).Count -ne 0 `
            -or @($ZetaPkg.errors).Count -eq 0) {
            throw "Unexpected non-executable runner audit-site.ps1 report (possible state bleed): $ZetaRaw"
        }
    }
    finally {
        if (Test-Path -LiteralPath $ZetaDir) {
            Remove-Item -LiteralPath $ZetaDir -Recurse -Force
        }
    }

    # Tampering with an installed file must fail PACKAGE-MANIFEST.txt before executing pride-runner.
    $ProbeLaunchInstalled = Join-Path $QibaPrideRoot (Join-Path 'inlineNeurodeskProbe' 'pride-launch.pl')
    $OrigLaunchContent = [IO.File]::ReadAllText($ProbeLaunchInstalled, [Text.Encoding]::UTF8)
    [IO.File]::WriteAllText($ProbeLaunchInstalled, $OrigLaunchContent + "# tampered`n", $Utf8NoBom)
    $ErrorActionPreference = 'Continue'
    $TamperRaw = (& $AuditScript -PrideRoot $QibaPrideRoot -InputRoot $QibaInputRoot -SkipRamCheck -Json | Out-String)
    $TamperExit = $LASTEXITCODE
    $ErrorActionPreference = 'Stop'
    [IO.File]::WriteAllText($ProbeLaunchInstalled, $OrigLaunchContent, $Utf8NoBom)
    if ($TamperExit -eq 0) {
        throw 'audit-site.ps1 failed to reject tampered installed package file'
    }
    $TamperObj = $TamperRaw | ConvertFrom-Json
    $TamperedProbe = @($TamperObj.packages | Where-Object { $_.install_dir -eq 'inlineNeurodeskProbe' })[0]
    if ($TamperObj.status -ne 'unhealthy' -or $TamperedProbe.package_manifest_ok -ne $false -or $TamperedProbe.self_check_ok -ne $false) {
        throw "Unexpected tampered audit-site.ps1 report: $TamperRaw"
    }

    # Drifted PRIDE XML must be caught by check-xml.
    [IO.File]::WriteAllText($ProbeXmlInstalled, $OrigXmlContent.Replace('Neurodesk PRIDE Scanner Probe', 'Drifted Probe Name'), $Utf8NoBom)
    $ErrorActionPreference = 'Continue'
    $DriftRaw = (& $AuditScript -PrideRoot $QibaPrideRoot -InputRoot $QibaInputRoot -SkipRamCheck -Json | Out-String)
    $DriftExit = $LASTEXITCODE
    $ErrorActionPreference = 'Stop'
    [IO.File]::WriteAllText($ProbeXmlInstalled, $OrigXmlContent, $Utf8NoBom)
    if ($DriftExit -eq 0) {
        throw 'audit-site.ps1 failed to catch drifted PRIDE XML'
    }
    $DriftObj = $DriftRaw | ConvertFrom-Json
    $DriftedProbe = @($DriftObj.packages | Where-Object { $_.app_id -eq 'probe' })[0]
    if ($DriftObj.status -ne 'unhealthy' -or $DriftedProbe.xml_ok -ne $false) {
        throw "Unexpected XML-drift audit-site.ps1 report: $DriftRaw"
    }

    # Orphan Neurodesk XML in packageconfiguration\ must be reported and fail the audit.
    $OrphanXmlPath = Join-Path $QibaPrideRoot (Join-Path 'packageconfiguration' 'Orphan.xml')
    [IO.File]::WriteAllText($OrphanXmlPath, "<Package><CommandLine>G:\Pride\missingDir\pride-launch.pl</CommandLine></Package>`n", $Utf8NoBom)
    $ErrorActionPreference = 'Continue'
    $OrphanRaw = (& $AuditScript -PrideRoot $QibaPrideRoot -InputRoot $QibaInputRoot -SkipRamCheck -Json | Out-String)
    $OrphanExit = $LASTEXITCODE
    $ErrorActionPreference = 'Stop'
    Remove-Item -LiteralPath $OrphanXmlPath -Force
    if ($OrphanExit -eq 0) {
        throw 'audit-site.ps1 failed to flag orphan PRIDE XML'
    }
    $OrphanObj = $OrphanRaw | ConvertFrom-Json
    if ($OrphanObj.status -ne 'unhealthy' -or -not ($OrphanObj.orphan_xmls -contains 'Orphan.xml')) {
        throw "Unexpected orphan-XML audit-site.ps1 report: $OrphanRaw"
    }

    # Uninstall with foreign + 0-byte XMLs still present in packageconfiguration\ (verifies ReadAllText fix).
    Remove-Item -LiteralPath $ActiveJobDir -Recurse -Force
    & $UninstallScript -App probe -PrideRoot $QibaPrideRoot -InputRoot $QibaInputRoot
    & $UninstallScript -App qiba-msk -PrideRoot $QibaPrideRoot -InputRoot $QibaInputRoot
    if (-not (Test-Path -LiteralPath $ForeignXmlPath -PathType Leaf) -or -not (Test-Path -LiteralPath $ZeroByteXmlPath -PathType Leaf)) {
        throw 'uninstall-bundle.ps1 unexpectedly removed unrelated foreign/empty XML files'
    }
    if (Test-Path -LiteralPath (Join-Path $QibaPrideRoot 'inlineQibaMskPride')) {
        throw 'uninstall-bundle.ps1 left inlineQibaMskPride behind'
    }
    if (Test-Path -LiteralPath (Join-Path $QibaPrideRoot (Join-Path 'packageconfiguration' 'QIBA_MSK.xml'))) {
        throw 'uninstall-bundle.ps1 left packageconfiguration/QIBA_MSK.xml behind'
    }

    Write-Host 'All bundle-script containment, single-source pin, qiba-msk, site-audit, and installer regression checks passed.'
}
finally {
    Pop-Location -ErrorAction SilentlyContinue
    if (Test-Path -LiteralPath $Work) {
        Remove-Item -LiteralPath $Work -Recurse -Force
    }
}
$global:LASTEXITCODE = 0
exit 0
