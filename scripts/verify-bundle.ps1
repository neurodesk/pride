param(
    [Parameter(Mandatory = $true)]
    [string]$Bundle
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$BundleItem = Get-Item -LiteralPath $Bundle -Force
if (($BundleItem.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
    throw "Bundle root must not be a symbolic link or junction: $Bundle"
}
$Root = (Resolve-Path -LiteralPath $Bundle).Path
$RootWithSep = $Root.TrimEnd('\', '/') + [IO.Path]::DirectorySeparatorChar
$ManifestFile = Join-Path $Root 'BUNDLE-MANIFEST.txt'
if (-not (Test-Path -LiteralPath $ManifestFile)) {
    throw "BUNDLE-MANIFEST.txt not found under $Root"
}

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

foreach ($RequiredNotice in @('neurodesk-pride.LICENSE', 'THIRD_PARTY_NOTICES.txt')) {
    $Matched = @($ActualFiles | Where-Object {
        [String]::Equals($_.Name, $RequiredNotice, [StringComparison]::OrdinalIgnoreCase) -and $_.Length -gt 0
    })
    if ($Matched.Count -eq 0) {
        throw "Required license/notice file missing or empty in bundle: $RequiredNotice"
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

$BundledDllFiles = @($ActualFiles | Where-Object {
    $_.Name.EndsWith('.dll', [StringComparison]::OrdinalIgnoreCase)
})
foreach ($DllFile in $BundledDllFiles) {
    if (-not $VcDllSet.Contains($DllFile.Name)) {
        throw "Unexpected or unrecognized DLL in bundle: $($DllFile.Name)"
    }
}

$BundledVcFiles = @($ActualFiles | Where-Object {
    $VcDllSet.Contains($_.Name) -or [String]::Equals($_.Name, 'VC_REDIST_NOTICE.txt', [StringComparison]::OrdinalIgnoreCase)
})
if ($BundledVcFiles.Count -gt 0) {
    foreach ($VcFile in $BundledVcFiles) {
        if (-not [String]::Equals($VcFile.DirectoryName, $PackageDir, [StringComparison]::Ordinal)) {
            throw "Visual C++ runtime file '$($VcFile.Name)' must reside in the package directory ($PackageDir), not $($VcFile.DirectoryName)"
        }
    }
    foreach ($RequiredDll in $VcRuntimeDllNames) {
        $MatchedDll = @($ActualFiles | Where-Object {
            [String]::Equals($_.DirectoryName, $PackageDir, [StringComparison]::Ordinal) `
                -and [String]::Equals($_.Name, $RequiredDll, [StringComparison]::OrdinalIgnoreCase) `
                -and $_.Length -gt 0
        })
        if ($MatchedDll.Count -eq 0) {
            throw "Incomplete Visual C++ runtime bundle: missing or empty $RequiredDll in $PackageDir"
        }
    }
    $VcNotice = @($ActualFiles | Where-Object {
        [String]::Equals($_.DirectoryName, $PackageDir, [StringComparison]::Ordinal) `
            -and [String]::Equals($_.Name, 'VC_REDIST_NOTICE.txt', [StringComparison]::OrdinalIgnoreCase) `
            -and $_.Length -gt 0
    })
    if ($VcNotice.Count -eq 0) {
        throw "Bundled Visual C++ runtime DLLs require non-empty VC_REDIST_NOTICE.txt in $PackageDir"
    }
}

Write-Host "Verified $($Entries.Count) bundled files against BUNDLE-MANIFEST.txt"
