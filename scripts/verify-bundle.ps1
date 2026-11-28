param(
    [Parameter(Mandatory = $true)]
    [string]$Bundle
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

function Assert-NoReparsePointInPath([string]$RawPath, [string]$Label) {
    $Resolved = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($RawPath)
    $FullPath = [IO.Path]::GetFullPath($Resolved)
    $RootPart = [IO.Path]::GetPathRoot($FullPath)
    if ([string]::IsNullOrEmpty($RootPart)) {
        throw "Could not determine root for ${Label}: $FullPath"
    }
    $Remainder = $FullPath.Substring($RootPart.Length)
    $Segments = @($Remainder -split '[\\/]' | Where-Object { -not [string]::IsNullOrEmpty($_) })
    $Current = $RootPart
    foreach ($Seg in $Segments) {
        $Current = Join-Path $Current $Seg
        if (Test-Path -LiteralPath $Current) {
            $Item = Get-Item -LiteralPath $Current -Force
            if (($Item.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
                throw "Symbolic link or junction refused in $Label path component: $Current"
            }
        }
    }
    return $FullPath
}

Assert-NoReparsePointInPath $Bundle 'bundle root' | Out-Null
$BundleItem = Get-Item -LiteralPath $Bundle -Force
if (($BundleItem.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
    throw "Bundle root must not be a symbolic link or junction: $Bundle"
}
$Root = (Resolve-Path -LiteralPath $Bundle).Path
$RootWithSep = $Root.TrimEnd('\', '/') + [IO.Path]::DirectorySeparatorChar
$ManifestFile = Join-Path $Root 'BUNDLE-MANIFEST.txt'
if (-not (Test-Path -LiteralPath $ManifestFile -PathType Leaf)) {
    throw "BUNDLE-MANIFEST.txt not found under $Root"
}
Assert-NoReparsePointInPath $ManifestFile 'BUNDLE-MANIFEST.txt' | Out-Null

function Assert-NotReparsePoint([string]$PathToCheck) {
    if (Test-Path -LiteralPath $PathToCheck) {
        $Item = Get-Item -LiteralPath $PathToCheck -Force
        if (($Item.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
            throw "Symbolic link or junction refused inside bundle: $PathToCheck"
        }
    }
}

function Resolve-ConfinedPath([string]$RelPath) {
    if ([string]::IsNullOrWhiteSpace($RelPath) -or [IO.Path]::IsPathRooted($RelPath)) {
        throw "Manifest path must be relative: $RelPath"
    }
    $Current = $Root
    foreach ($seg in ($RelPath -split '[\\/]')) {
        if ($seg -eq '' -or $seg -eq '.' -or $seg -eq '..' -or $seg.Contains(':') -or $seg.EndsWith('.') -or $seg.EndsWith(' ')) {
            throw "Unsafe path segment in manifest entry: $RelPath"
        }
        $Current = Join-Path $Current $seg
        Assert-NotReparsePoint $Current
    }
    $Full = [IO.Path]::GetFullPath($Current)
    if (-not $Full.StartsWith($RootWithSep, [StringComparison]::OrdinalIgnoreCase)) {
        throw "Manifest path escapes bundle root: $RelPath"
    }
    return $Full
}

$Entries = @{}
$EntryFullPaths = @{}
$EntryRelPaths = @{}
$InTable = $false
foreach ($Line in Get-Content -LiteralPath $ManifestFile) {
    if ($Line -eq 'SHA-256  path') { $InTable = $true; continue }
    if (-not $InTable -or [string]::IsNullOrWhiteSpace($Line)) { continue }
    if ($Line -notmatch '^([0-9A-Fa-f]{64})  (.+)$') {
        throw "Malformed manifest line: $Line"
    }
    $Hash = $Matches[1].ToUpperInvariant()
    $Rel  = $Matches[2]
    $Full = Resolve-ConfinedPath $Rel
    $Key  = $Full.ToLowerInvariant()
    if ($Entries.ContainsKey($Key)) {
        throw "Duplicate manifest entry resolving to same file: $Rel"
    }
    $Entries[$Key] = $Hash
    $EntryFullPaths[$Key] = $Full
    $EntryRelPaths[$Key] = $Rel
}

if ($Entries.Count -eq 0) {
    throw "No file entries found in $ManifestFile"
}

$AllItems = Get-ChildItem -LiteralPath $Root -Recurse -Force
foreach ($Item in $AllItems) {
    if (($Item.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
        throw "Symbolic link or junction refused inside bundle: $($Item.FullName)"
    }
}

$ActualFiles = $AllItems |
    Where-Object { -not $_.PSIsContainer -and $_.FullName -ne $ManifestFile }

foreach ($Key in $Entries.Keys) {
    $Rel  = $EntryRelPaths[$Key]
    $Full = $EntryFullPaths[$Key]
    if (-not (Test-Path -LiteralPath $Full -PathType Leaf)) { throw "Missing bundled file: $Rel" }
    $Actual = (Get-FileHash -LiteralPath $Full -Algorithm SHA256).Hash.ToUpperInvariant()
    if ($Actual -ne $Entries[$Key]) {
        throw "SHA-256 mismatch for ${Rel}: expected $($Entries[$Key]), got $Actual"
    }
}

foreach ($FileItem in $ActualFiles) {
    $Key = ([IO.Path]::GetFullPath($FileItem.FullName)).ToLowerInvariant()
    if (-not $Entries.ContainsKey($Key)) {
        throw "Unexpected file not listed in BUNDLE-MANIFEST.txt: $($FileItem.FullName.Substring($RootWithSep.Length))"
    }
}

$VcRuntimeDllNames = @(
    'msvcp140.dll', 'msvcp140_1.dll', 'msvcp140_2.dll',
    'msvcp140_atomic_wait.dll', 'msvcp140_codecvt_ids.dll',
    'vcruntime140.dll', 'vcruntime140_1.dll', 'concrt140.dll'
)
$VcDllSet = New-Object 'System.Collections.Generic.HashSet[string]' ([StringComparer]::OrdinalIgnoreCase)
foreach ($Name in $VcRuntimeDllNames) { [void]$VcDllSet.Add($Name) }

$RunnerFiles = @($ActualFiles | Where-Object {
    [String]::Equals($_.Name, 'pride-runner.exe', [StringComparison]::OrdinalIgnoreCase)
})
if ($RunnerFiles.Count -ne 1) {
    throw "Expected exactly one pride-runner.exe in bundle; found $($RunnerFiles.Count)"
}
$PackageDir = $RunnerFiles[0].DirectoryName

foreach ($RequiredNotice in @('neurodesk-pride.LICENSE', 'NOTICE', 'THIRD_PARTY_NOTICES.txt', 'PACKAGE-MANIFEST.txt')) {
    $Matched = @($ActualFiles | Where-Object {
        [String]::Equals($_.DirectoryName, $PackageDir, [StringComparison]::Ordinal) `
            -and [String]::Equals($_.Name, $RequiredNotice, [StringComparison]::OrdinalIgnoreCase) `
            -and $_.Length -gt 0
    })
    if ($Matched.Count -eq 0) {
        throw "Required license/notice file missing or empty in package directory ${PackageDir}: $RequiredNotice"
    }
}

# Validate inner PACKAGE-MANIFEST.txt coverage and SHA-256 hashes against every file in $PackageDir.
$PkgManifestPath = Join-Path $PackageDir 'PACKAGE-MANIFEST.txt'
Assert-NoReparsePointInPath $PkgManifestPath 'PACKAGE-MANIFEST.txt' | Out-Null
$PkgDirWithSep = $PackageDir.TrimEnd('\', '/') + [IO.Path]::DirectorySeparatorChar
$PkgEntries = @{}
$InPkgTable = $false
foreach ($Line in Get-Content -LiteralPath $PkgManifestPath) {
    if ($Line -eq 'SHA-256  path') { $InPkgTable = $true; continue }
    if (-not $InPkgTable -or [string]::IsNullOrWhiteSpace($Line)) { continue }
    if ($Line -notmatch '^([0-9A-Fa-f]{64})  (.+)$') {
        throw "Malformed PACKAGE-MANIFEST.txt line: $Line"
    }
    $PkgHash = $Matches[1].ToUpperInvariant()
    $PkgRel  = $Matches[2]
    if ([IO.Path]::IsPathRooted($PkgRel) -or $PkgRel.Contains(':') -or (($PkgRel -split '[\\/]') -contains '..')) {
        throw "Unsafe relative path in PACKAGE-MANIFEST.txt: $PkgRel"
    }
    $PkgFull = [IO.Path]::GetFullPath((Join-Path $PackageDir $PkgRel))
    if (-not $PkgFull.StartsWith($PkgDirWithSep, [StringComparison]::OrdinalIgnoreCase)) {
        throw "PACKAGE-MANIFEST.txt entry escapes package directory: $PkgRel"
    }
    $PkgKey = $PkgFull.ToLowerInvariant()
    if ($PkgEntries.ContainsKey($PkgKey)) {
        throw "Duplicate entry in PACKAGE-MANIFEST.txt: $PkgRel"
    }
    if (-not $Entries.ContainsKey($PkgKey)) {
        throw "PACKAGE-MANIFEST.txt entry missing from outer BUNDLE-MANIFEST.txt: $PkgRel"
    }
    if ($Entries[$PkgKey] -ne $PkgHash) {
        throw "PACKAGE-MANIFEST.txt hash disagrees with BUNDLE-MANIFEST.txt for $PkgRel"
    }
    $PkgEntries[$PkgKey] = $PkgHash
}
$PackageFiles = @($ActualFiles | Where-Object {
    $_.FullName.StartsWith($PkgDirWithSep, [StringComparison]::OrdinalIgnoreCase) `
        -and -not [String]::Equals($_.FullName, $PkgManifestPath, [StringComparison]::OrdinalIgnoreCase)
})
if ($PkgEntries.Count -ne $PackageFiles.Count) {
    throw "PACKAGE-MANIFEST.txt entry count ($($PkgEntries.Count)) disagrees with package file count ($($PackageFiles.Count))"
}
foreach ($PkgFile in $PackageFiles) {
    $PkgKey = ([IO.Path]::GetFullPath($PkgFile.FullName)).ToLowerInvariant()
    if (-not $PkgEntries.ContainsKey($PkgKey)) {
        throw "Package file missing from PACKAGE-MANIFEST.txt: $($PkgFile.FullName.Substring($PkgDirWithSep.Length))"
    }
}

$AppManifestPath = Join-Path $PackageDir 'app.toml'
if (-not (Test-Path -LiteralPath $AppManifestPath -PathType Leaf)) {
    throw "Required app.toml not found in package directory $PackageDir"
}
Assert-NoReparsePointInPath $AppManifestPath 'app.toml' | Out-Null
$BundleAppId = $null
foreach ($ManifestLine in Get-Content -LiteralPath $AppManifestPath) {
    $TrimmedLine = $ManifestLine.Trim()
    if ($TrimmedLine.StartsWith('[')) { break }
    if ($TrimmedLine -match '^id\s*=\s*"([^"]+)"') {
        $BundleAppId = $Matches[1]
        break
    }
}
if ([string]::IsNullOrWhiteSpace($BundleAppId)) {
    throw "Could not determine top-level app id from $AppManifestPath"
}

$OrtBindingSubPath = Join-Path 'app' (Join-Path 'node_modules' (Join-Path 'onnxruntime-node' (Join-Path 'bin' (Join-Path 'napi-v6' (Join-Path 'win32' 'x64')))))
$AllowedDllSubtree = $null
$AllowedVcDirs = New-Object 'System.Collections.Generic.HashSet[string]' ([StringComparer]::Ordinal)
$RequiredVcDirs = New-Object 'System.Collections.Generic.HashSet[string]' ([StringComparer]::Ordinal)
$RequiredExtraNotices = @()
$DisallowAllNativeLibraries = $false

switch ($BundleAppId) {
    'probe' {
        [void]$AllowedVcDirs.Add($PackageDir)
    }
    'qiba-msk' {
        [void]$AllowedVcDirs.Add($PackageDir)
    }
    'qsmxt' {
        [void]$AllowedVcDirs.Add($PackageDir)
        [void]$RequiredVcDirs.Add($PackageDir)
        $RequiredExtraNotices = @('qsmxt.LICENSE', 'dcm2niix.LICENSE')
    }
    'synthseg' {
        $AllowedDllSubtree = (Join-Path $PackageDir 'synthseg') + [IO.Path]::DirectorySeparatorChar
        $BindingDir = Join-Path $PackageDir (Join-Path 'synthseg' $OrtBindingSubPath)
        [void]$AllowedVcDirs.Add($PackageDir)
        [void]$AllowedVcDirs.Add($BindingDir)
        [void]$RequiredVcDirs.Add($BindingDir)
        [void]$RequiredVcDirs.Add($PackageDir)
        $RequiredExtraNotices = @('dcm2niix.LICENSE', (Join-Path 'synthseg' 'LICENSE'), (Join-Path 'synthseg' 'NOTICE'))
    }
    'synthsr' {
        $SynthSrDir = Join-Path $PackageDir 'synthsr'
        $AllowedDllSubtree = $SynthSrDir + [IO.Path]::DirectorySeparatorChar
        [void]$AllowedVcDirs.Add($PackageDir)
        [void]$AllowedVcDirs.Add($SynthSrDir)
        [void]$RequiredVcDirs.Add($SynthSrDir)
        [void]$RequiredVcDirs.Add($PackageDir)
        $RequiredExtraNotices = @('dcm2niix.LICENSE', (Join-Path 'synthsr' 'LICENSE'), (Join-Path 'synthsr' 'NOTICE'), (Join-Path 'synthsr' 'THIRD_PARTY_NOTICES.md'))
    }
    'flames' {
        $AllowedDllSubtree = (Join-Path $PackageDir 'flames') + [IO.Path]::DirectorySeparatorChar
        $BindingDir = Join-Path $PackageDir (Join-Path 'flames' $OrtBindingSubPath)
        [void]$AllowedVcDirs.Add($PackageDir)
        [void]$AllowedVcDirs.Add($BindingDir)
        [void]$RequiredVcDirs.Add($BindingDir)
        [void]$RequiredVcDirs.Add($PackageDir)
        $RequiredExtraNotices = @('dcm2niix.LICENSE', (Join-Path 'flames' 'LICENSE'), (Join-Path 'flames' 'NOTICE'))
    }
    'n4' {
        # n4 (pure WASM + static Node launcher) and dcm2niix.exe v1.0.20261029 are statically
        # linked with zero VC++ CRT imports; neither .dll nor .node binaries belong in this bundle.
        $DisallowAllNativeLibraries = $true
        $RequiredExtraNotices = @('dcm2niix.LICENSE', (Join-Path 'n4' 'LICENSE'), (Join-Path 'n4' 'NOTICE'))
    }
    'brainchop' {
        # brainchop (pure WASM + static Node launcher) and dcm2niix.exe v1.0.20261029 are statically
        # linked with zero VC++ CRT imports; neither .dll nor .node binaries belong in this bundle.
        $DisallowAllNativeLibraries = $true
        $RequiredExtraNotices = @(
            'dcm2niix.LICENSE',
            (Join-Path 'brainchop' 'LICENSE'),
            (Join-Path 'brainchop' 'NOTICE'),
            (Join-Path 'brainchop' (Join-Path 'app' (Join-Path 'node_modules' (Join-Path '@brainchop' (Join-Path 'core' 'THIRD_PARTY_NOTICES.md'))))),
            (Join-Path 'brainchop' (Join-Path 'licenses' (Join-Path 'node' 'LICENSE')))
        )
    }
    'totalsegmentator' {
        $AllowedDllSubtree = (Join-Path $PackageDir 'totalsegmentator') + [IO.Path]::DirectorySeparatorChar
        $BindingDir = Join-Path $PackageDir (Join-Path 'totalsegmentator' $OrtBindingSubPath)
        [void]$AllowedVcDirs.Add($PackageDir)
        [void]$AllowedVcDirs.Add($BindingDir)
        [void]$RequiredVcDirs.Add($BindingDir)
        [void]$RequiredVcDirs.Add($PackageDir)
        $RequiredExtraNotices = @(
            'dcm2niix.LICENSE',
            (Join-Path 'totalsegmentator' 'LICENSE'),
            (Join-Path 'totalsegmentator' 'NOTICE'),
            (Join-Path 'totalsegmentator' (Join-Path 'licenses' (Join-Path 'node' 'LICENSE'))),
            (Join-Path 'totalsegmentator' (Join-Path 'licenses' (Join-Path 'onnxruntime' 'LICENSE'))),
            (Join-Path 'totalsegmentator' (Join-Path 'licenses' (Join-Path 'npm' 'THIRD_PARTY.txt')))
        )
    }
    default {
        throw "Unrecognized app id '$BundleAppId' in $AppManifestPath"
    }
}

foreach ($ExtraNoticeRel in $RequiredExtraNotices) {
    $ExtraNoticeFull = [IO.Path]::GetFullPath((Join-Path $PackageDir $ExtraNoticeRel))
    $MatchedNotice = @($ActualFiles | Where-Object {
        [String]::Equals([IO.Path]::GetFullPath($_.FullName), $ExtraNoticeFull, [StringComparison]::OrdinalIgnoreCase) `
            -and $_.Length -gt 0
    })
    if ($MatchedNotice.Count -eq 0) {
        throw "Required upstream license/notice file missing or empty for app '$BundleAppId': $ExtraNoticeRel"
    }
}

# Reject unexpected native libraries (.dll and Node native addons .node).
# Zero-DLL WASM bundles (`n4`, `brainchop`) reject ALL .dll and .node files outright.
# Other bundles allow .dll/.node only inside their declared upstream subtree, plus the 8 recognized
# VC++ runtime DLLs in $AllowedVcDirs (still covered by BUNDLE-MANIFEST.txt and PACKAGE-MANIFEST.txt).
$BundledNativeFiles = @($ActualFiles | Where-Object {
    $_.Name.EndsWith('.dll', [StringComparison]::OrdinalIgnoreCase) `
        -or $_.Name.EndsWith('.node', [StringComparison]::OrdinalIgnoreCase)
})
foreach ($NativeFile in $BundledNativeFiles) {
    $RelNative = $NativeFile.FullName.Substring($RootWithSep.Length)
    if ($DisallowAllNativeLibraries) {
        throw "Zero-DLL bundle '$BundleAppId' must not contain native library: $RelNative"
    }
    $InsideAllowedSubtree = (-not [string]::IsNullOrEmpty($AllowedDllSubtree)) `
        -and $NativeFile.FullName.StartsWith($AllowedDllSubtree, [StringComparison]::OrdinalIgnoreCase)
    $IsRecognizedVcDll = $NativeFile.Name.EndsWith('.dll', [StringComparison]::OrdinalIgnoreCase) `
        -and $VcDllSet.Contains($NativeFile.Name)
    if (-not $InsideAllowedSubtree -and -not $IsRecognizedVcDll) {
        throw "Unexpected or unrecognized DLL/native addon in '$BundleAppId' bundle: $RelNative"
    }
}

# Validate VC++ runtime completeness and VC_REDIST_NOTICE.txt in every permitted directory that
# contains any VC++ runtime file, plus every app-mandatory directory.

$BundledVcFiles = @($ActualFiles | Where-Object {
    $VcDllSet.Contains($_.Name) -or [String]::Equals($_.Name, 'VC_REDIST_NOTICE.txt', [StringComparison]::OrdinalIgnoreCase)
})
foreach ($VcFile in $BundledVcFiles) {
    if (-not $AllowedVcDirs.Contains($VcFile.DirectoryName)) {
        throw "Visual C++ runtime file '$($VcFile.Name)' is in disallowed directory $($VcFile.DirectoryName)"
    }
    [void]$RequiredVcDirs.Add($VcFile.DirectoryName)
}
foreach ($VcDir in $RequiredVcDirs) {
    foreach ($RequiredDll in $VcRuntimeDllNames) {
        $MatchedDll = @($ActualFiles | Where-Object {
            [String]::Equals($_.DirectoryName, $VcDir, [StringComparison]::Ordinal) `
                -and [String]::Equals($_.Name, $RequiredDll, [StringComparison]::OrdinalIgnoreCase) `
                -and $_.Length -gt 0
        })
        if ($MatchedDll.Count -eq 0) {
            throw "Incomplete Visual C++ runtime bundle: missing or empty $RequiredDll in $VcDir"
        }
    }
    $VcNotice = @($ActualFiles | Where-Object {
        [String]::Equals($_.DirectoryName, $VcDir, [StringComparison]::Ordinal) `
            -and [String]::Equals($_.Name, 'VC_REDIST_NOTICE.txt', [StringComparison]::OrdinalIgnoreCase) `
            -and $_.Length -gt 0
    })
    if ($VcNotice.Count -eq 0) {
        throw "Bundled Visual C++ runtime DLLs require non-empty VC_REDIST_NOTICE.txt in $VcDir"
    }
}

Write-Host "Verified $($Entries.Count) bundled files against BUNDLE-MANIFEST.txt"
