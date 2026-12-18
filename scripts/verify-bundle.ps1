param(
    [Parameter(Mandatory = $true)]
    [string]$Bundle,
    [string]$ExpectedManifest = ''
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

function Test-OrdEq([string]$A, [string]$B) {
    return [String]::Equals($A, $B, [StringComparison]::Ordinal)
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
        if ([string]::IsNullOrEmpty($seg) -or (Test-OrdEq $seg '.') -or (Test-OrdEq $seg '..') -or $seg.IndexOf([char]':') -ge 0 -or $seg.EndsWith('.', [StringComparison]::Ordinal) -or $seg.EndsWith(' ', [StringComparison]::Ordinal)) {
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
    if ([IO.Path]::IsPathRooted($PkgRel) -or $PkgRel.IndexOf([char]':') -ge 0 -or @($PkgRel -split '[\\/]' | Where-Object { Test-OrdEq $_ '..' }).Count -gt 0) {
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

if (-not [string]::IsNullOrWhiteSpace($ExpectedManifest)) {
    $ExpectedManifestFull = Assert-NoReparsePointInPath $ExpectedManifest 'expected manifest'
    if (-not (Test-Path -LiteralPath $ExpectedManifestFull -PathType Leaf)) {
        throw "Expected manifest not found: $ExpectedManifestFull"
    }
    $ActualManifestHash = (Get-FileHash -LiteralPath $AppManifestPath -Algorithm SHA256).Hash.ToUpperInvariant()
    $ExpectedManifestHash = (Get-FileHash -LiteralPath $ExpectedManifestFull -Algorithm SHA256).Hash.ToUpperInvariant()
    if ($ActualManifestHash -ne $ExpectedManifestHash) {
        throw "Bundled app.toml ($ActualManifestHash) does not match expected manifest $ExpectedManifestFull ($ExpectedManifestHash)"
    }
}

$WindowsReservedNames = New-Object 'System.Collections.Generic.HashSet[string]' ([StringComparer]::OrdinalIgnoreCase)
foreach ($DevName in @('CON', 'PRN', 'AUX', 'NUL',
        'COM0', 'COM1', 'COM2', 'COM3', 'COM4', 'COM5', 'COM6', 'COM7', 'COM8', 'COM9',
        'LPT0', 'LPT1', 'LPT2', 'LPT3', 'LPT4', 'LPT5', 'LPT6', 'LPT7', 'LPT8', 'LPT9',
        "COM$([char]0x00B9)", "COM$([char]0x00B2)", "COM$([char]0x00B3)",
        "LPT$([char]0x00B9)", "LPT$([char]0x00B2)", "LPT$([char]0x00B3)")) {
    [void]$WindowsReservedNames.Add($DevName)
}

function Assert-SafePackagingRelPath([string]$RelPath, [string]$FieldName) {
    if ([string]::IsNullOrWhiteSpace($RelPath) -or $RelPath.StartsWith('/', [StringComparison]::Ordinal) -or $RelPath.EndsWith('/', [StringComparison]::Ordinal) -or $RelPath.IndexOf([char]'\') -ge 0 -or $RelPath.IndexOf([char]':') -ge 0) {
        throw "Unsafe relative path in [packaging].$FieldName ($AppManifestPath): '$RelPath'"
    }
    foreach ($Ch in $RelPath.ToCharArray()) {
        $Code = [int]$Ch
        if ($Code -lt 0x20 -or $Code -eq 0x7F -or '<>|?*"'.IndexOf([char]$Ch) -ge 0) {
            throw "Unsafe character in [packaging].$FieldName ($AppManifestPath): '$RelPath'"
        }
    }
    foreach ($Seg in ($RelPath -split '/')) {
        if ([string]::IsNullOrEmpty($Seg) -or (Test-OrdEq $Seg '.') -or (Test-OrdEq $Seg '..') -or $Seg.EndsWith('.', [StringComparison]::Ordinal) -or $Seg.EndsWith(' ', [StringComparison]::Ordinal) -or $Seg.StartsWith(' ', [StringComparison]::Ordinal)) {
            throw "Unsafe path segment in [packaging].$FieldName ($AppManifestPath): '$RelPath'"
        }
        $Stem = ($Seg -split '\.')[0]
        if ($WindowsReservedNames.Contains($Stem)) {
            throw "Reserved Windows device name in [packaging].$FieldName ($AppManifestPath): '$RelPath'"
        }
    }
}

# Zero-execution TOML 1.0 scanner for app.toml: handles basic/literal/multiline strings,
# comments, arrays, inline tables, and table headers without executing any bundle binaries.
function Skip-TomlTrivia([string]$Text, [hashtable]$C, [bool]$SkipNewlines) {
    $Len = $Text.Length
    while ($C.i -lt $Len) {
        $Ch = $Text[$C.i]
        if ($Ch -eq ' ' -or $Ch -eq "`t") {
            $C.i++
        }
        elseif ($SkipNewlines -and ($Ch -eq "`r" -or $Ch -eq "`n")) {
            $C.i++
        }
        elseif ($Ch -eq '#') {
            while ($C.i -lt $Len -and $Text[$C.i] -ne "`n" -and $Text[$C.i] -ne "`r") {
                $C.i++
            }
        }
        else {
            break
        }
    }
}

function Read-TomlString([string]$Text, [hashtable]$C, [string]$ManifestPath) {
    Skip-TomlTrivia $Text $C $false
    $Len = $Text.Length
    if ($C.i -ge $Len) { throw "Unexpected EOF while reading TOML string in $ManifestPath" }
    $Quote = $Text[$C.i]
    if ($Quote -ne '"' -and $Quote -ne "'") {
        throw "Expected TOML string at offset $($C.i) in $ManifestPath"
    }
    $IsMultiline = (($C.i + 2) -lt $Len) -and ($Text[$C.i + 1] -eq $Quote) -and ($Text[$C.i + 2] -eq $Quote)
    $Sb = [System.Text.StringBuilder]::new()

    if ($IsMultiline) {
        $C.i += 3
        if ($C.i -lt $Len -and $Text[$C.i] -eq "`r" -and ($C.i + 1) -lt $Len -and $Text[$C.i + 1] -eq "`n") {
            $C.i += 2
        }
        elseif ($C.i -lt $Len -and $Text[$C.i] -eq "`n") {
            $C.i++
        }
        while ($C.i -lt $Len) {
            if (($C.i + 2) -lt $Len -and $Text[$C.i] -eq $Quote -and $Text[$C.i + 1] -eq $Quote -and $Text[$C.i + 2] -eq $Quote) {
                $Run = 3
                while (($C.i + $Run) -lt $Len -and $Text[$C.i + $Run] -eq $Quote -and $Run -lt 5) { $Run++ }
                for ($k = 0; $k -lt ($Run - 3); $k++) { [void]$Sb.Append($Quote) }
                $C.i += $Run
                return $Sb.ToString()
            }
            $Ch = $Text[$C.i]
            if ($Quote -eq '"' -and $Ch -eq '\') {
                $C.i++
                if ($C.i -ge $Len) { throw "Unterminated escape in multiline string ($ManifestPath)" }
                $Esc = $Text[$C.i]
                if ($Esc -eq "`r" -or $Esc -eq "`n" -or $Esc -eq ' ' -or $Esc -eq "`t") {
                    while ($C.i -lt $Len -and ($Text[$C.i] -eq ' ' -or $Text[$C.i] -eq "`t" -or $Text[$C.i] -eq "`r" -or $Text[$C.i] -eq "`n")) {
                        $C.i++
                    }
                    continue
                }
                [void]$Sb.Append((Read-TomlEscape $Text $C $ManifestPath))
                continue
            }
            [void]$Sb.Append($Ch)
            $C.i++
        }
        throw "Unterminated multiline TOML string in $ManifestPath"
    }

    $C.i++
    while ($C.i -lt $Len) {
        $Ch = $Text[$C.i]
        if ($Ch -eq "`r" -or $Ch -eq "`n") {
            throw "Unterminated single-line TOML string in $ManifestPath"
        }
        if ($Ch -eq $Quote) {
            $C.i++
            return $Sb.ToString()
        }
        if ($Quote -eq '"' -and $Ch -eq '\') {
            $C.i++
            [void]$Sb.Append((Read-TomlEscape $Text $C $ManifestPath))
            continue
        }
        [void]$Sb.Append($Ch)
        $C.i++
    }
    throw "Unterminated TOML string in $ManifestPath"
}

function Read-TomlEscape([string]$Text, [hashtable]$C, [string]$ManifestPath) {
    if ($C.i -ge $Text.Length) { throw "Unterminated TOML escape in $ManifestPath" }
    $Esc = $Text[$C.i]
    $C.i++
    switch ([int][char]$Esc) {
        0x62 { return "`b" }  # 'b'
        0x74 { return "`t" }  # 't'
        0x6E { return "`n" }  # 'n'
        0x66 { return "`f" }  # 'f'
        0x72 { return "`r" }  # 'r'
        0x22 { return '"' }   # '"'
        0x5C { return '\' }   # '\'
        0x75 {                # 'u'
            if (($C.i + 4) -gt $Text.Length) { throw "Truncated \\u escape in $ManifestPath" }
            $Hex = $Text.Substring($C.i, 4); $C.i += 4
            return [char]::ConvertFromUtf32([Convert]::ToInt32($Hex, 16))
        }
        0x55 {                # 'U'
            if (($C.i + 8) -gt $Text.Length) { throw "Truncated \\U escape in $ManifestPath" }
            $Hex = $Text.Substring($C.i, 8); $C.i += 8
            return [char]::ConvertFromUtf32([Convert]::ToInt32($Hex, 16))
        }
        default { throw "Unsupported TOML escape '\\$Esc' in $ManifestPath" }
    }
}

function Read-TomlKeySegment([string]$Text, [hashtable]$C, [string]$ManifestPath) {
    Skip-TomlTrivia $Text $C $false
    if ($C.i -ge $Text.Length) { throw "Unexpected EOF reading TOML key in $ManifestPath" }
    $Ch = $Text[$C.i]
    if ($Ch -eq '"' -or $Ch -eq "'") {
        return Read-TomlString $Text $C $ManifestPath
    }
    $Start = $C.i
    while ($C.i -lt $Text.Length -and $Text[$C.i] -match '[A-Za-z0-9_-]') { $C.i++ }
    if ($C.i -eq $Start) {
        throw "Expected TOML key at offset $($C.i) in $ManifestPath"
    }
    return $Text.Substring($Start, $C.i - $Start)
}

function Read-TomlKeySegments([string]$Text, [hashtable]$C, [string]$ManifestPath) {
    $Parts = [System.Collections.Generic.List[string]]::new()
    [void]$Parts.Add((Read-TomlKeySegment $Text $C $ManifestPath))
    while ($true) {
        Skip-TomlTrivia $Text $C $false
        if ($C.i -lt $Text.Length -and $Text[$C.i] -eq '.') {
            $C.i++
            [void]$Parts.Add((Read-TomlKeySegment $Text $C $ManifestPath))
        }
        else {
            break
        }
    }
    return ,$Parts
}

function Skip-TomlValue([string]$Text, [hashtable]$C, [string]$ManifestPath) {
    Skip-TomlTrivia $Text $C $false
    if ($C.i -ge $Text.Length) { throw "Expected TOML value before EOF in $ManifestPath" }
    $Ch = $Text[$C.i]
    if ($Ch -eq '"' -or $Ch -eq "'") {
        [void](Read-TomlString $Text $C $ManifestPath)
        return
    }
    if ($Ch -eq '[') {
        $C.i++
        while ($true) {
            Skip-TomlTrivia $Text $C $true
            if ($C.i -ge $Text.Length) { throw "Unterminated TOML array in $ManifestPath" }
            if ($Text[$C.i] -eq ']') { $C.i++; return }
            Skip-TomlValue $Text $C $ManifestPath
            Skip-TomlTrivia $Text $C $true
            if ($C.i -lt $Text.Length -and $Text[$C.i] -eq ',') { $C.i++; continue }
            if ($C.i -lt $Text.Length -and $Text[$C.i] -eq ']') { $C.i++; return }
            throw "Expected ',' or ']' in TOML array at offset $($C.i) in $ManifestPath"
        }
    }
    if ($Ch -eq '{') {
        $C.i++
        while ($true) {
            Skip-TomlTrivia $Text $C $false
            if ($C.i -ge $Text.Length) { throw "Unterminated TOML inline table in $ManifestPath" }
            if ($Text[$C.i] -eq '}') { $C.i++; return }
            [void](Read-TomlKeySegments $Text $C $ManifestPath)
            Skip-TomlTrivia $Text $C $false
            if ($C.i -ge $Text.Length -or $Text[$C.i] -ne '=') {
                throw "Expected '=' in TOML inline table at offset $($C.i) in $ManifestPath"
            }
            $C.i++
            Skip-TomlValue $Text $C $ManifestPath
            Skip-TomlTrivia $Text $C $false
            if ($C.i -lt $Text.Length -and $Text[$C.i] -eq ',') { $C.i++; continue }
            if ($C.i -lt $Text.Length -and $Text[$C.i] -eq '}') { $C.i++; return }
            throw "Expected ',' or '}' in TOML inline table at offset $($C.i) in $ManifestPath"
        }
    }
    $Start = $C.i
    while ($C.i -lt $Text.Length) {
        $Cur = $Text[$C.i]
        if ($Cur -eq "`r" -or $Cur -eq "`n" -or $Cur -eq '#' -or $Cur -eq ',' -or $Cur -eq ']' -or $Cur -eq '}') {
            break
        }
        $C.i++
    }
    if ($C.i -eq $Start) {
        throw "Empty TOML value at offset $($C.i) in $ManifestPath"
    }
}

function Read-InlineWebappCliAssetId([string]$Text, [hashtable]$C, [string]$ManifestPath) {
    Skip-TomlTrivia $Text $C $false
    if ($C.i -ge $Text.Length -or $Text[$C.i] -ne '{') {
        Skip-TomlValue $Text $C $ManifestPath
        return $null
    }
    $C.i++
    $CliId = $null
    while ($true) {
        Skip-TomlTrivia $Text $C $false
        if ($C.i -ge $Text.Length) { throw "Unterminated TOML inline table in $ManifestPath" }
        if ($Text[$C.i] -eq '}') { $C.i++; return $CliId }
        $InlineKey = Read-TomlKeySegments $Text $C $ManifestPath
        Skip-TomlTrivia $Text $C $false
        if ($C.i -ge $Text.Length -or $Text[$C.i] -ne '=') {
            throw "Expected '=' in TOML inline table at offset $($C.i) in $ManifestPath"
        }
        $C.i++
        if ($InlineKey.Count -eq 1 -and (Test-OrdEq $InlineKey[0] 'cli_asset_id')) {
            $CliId = Read-TomlString $Text $C $ManifestPath
        }
        else {
            Skip-TomlValue $Text $C $ManifestPath
        }
        Skip-TomlTrivia $Text $C $false
        if ($C.i -lt $Text.Length -and $Text[$C.i] -eq ',') { $C.i++; continue }
        if ($C.i -lt $Text.Length -and $Text[$C.i] -eq '}') { $C.i++; return $CliId }
        throw "Expected ',' or '}' in TOML inline table at offset $($C.i) in $ManifestPath"
    }
}

function Read-TomlBool([string]$Text, [hashtable]$C, [string]$ManifestPath) {
    Skip-TomlTrivia $Text $C $false
    if ($Text.Substring($C.i).StartsWith('true', [StringComparison]::Ordinal)) {
        $Next = $C.i + 4
        if ($Next -ge $Text.Length -or $Text[$Next] -match '[\s#,\]\}]') {
            $C.i = $Next
            return $true
        }
    }
    if ($Text.Substring($C.i).StartsWith('false', [StringComparison]::Ordinal)) {
        $Next = $C.i + 5
        if ($Next -ge $Text.Length -or $Text[$Next] -match '[\s#,\]\}]') {
            $C.i = $Next
            return $false
        }
    }
    throw "Expected TOML boolean at offset $($C.i) in $ManifestPath"
}

function Read-TomlStringArray([string]$Text, [hashtable]$C, [string]$ManifestPath) {
    Skip-TomlTrivia $Text $C $false
    if ($C.i -ge $Text.Length -or $Text[$C.i] -ne '[') {
        throw "Expected '[' starting TOML array at offset $($C.i) in $ManifestPath"
    }
    $C.i++
    $Items = [System.Collections.Generic.List[string]]::new()
    while ($true) {
        Skip-TomlTrivia $Text $C $true
        if ($C.i -ge $Text.Length) { throw "Unterminated TOML string array in $ManifestPath" }
        if ($Text[$C.i] -eq ']') { $C.i++; return ,$Items }
        [void]$Items.Add((Read-TomlString $Text $C $ManifestPath))
        Skip-TomlTrivia $Text $C $true
        if ($C.i -lt $Text.Length -and $Text[$C.i] -eq ',') { $C.i++; continue }
        if ($C.i -lt $Text.Length -and $Text[$C.i] -eq ']') { $C.i++; return ,$Items }
        throw "Expected ',' or ']' in TOML string array at offset $($C.i) in $ManifestPath"
    }
}

function Read-PackagingPolicy([string]$ManifestPath) {
    $Text = [IO.File]::ReadAllText($ManifestPath, [System.Text.UTF8Encoding]::new($false))
    if ($Text.Length -gt 0 -and [int]$Text[0] -eq 0xFEFF) {
        $Text = $Text.Substring(1)
    }
    $C = @{ i = 0 }
    $Policy = @{
        app_id                 = $null
        found                  = $false
        has_webapp             = $false
        webapp_cli_asset_id    = $null
        assets                 = [System.Collections.Generic.List[hashtable]]::new()
        requires_vc_runtime    = $false
        disallow_native_libs   = $false
        vc_extra_rel_dir       = $null
        allowed_native_subtree = $null
        required_notices       = [System.Collections.Generic.List[string]]::new()
    }
    $SeenKeys = New-Object 'System.Collections.Generic.HashSet[string]' ([StringComparer]::Ordinal)
    $CurrentTableSegs = [System.Collections.Generic.List[string]]::new()
    $CurrentAsset = $null

    while ($true) {
        Skip-TomlTrivia $Text $C $true
        if ($C.i -ge $Text.Length) { break }

        if ($Text[$C.i] -eq '[') {
            $IsArrayTable = (($C.i + 1) -lt $Text.Length -and $Text[$C.i + 1] -eq '[')
            $C.i += if ($IsArrayTable) { 2 } else { 1 }
            $TableSegs = Read-TomlKeySegments $Text $C $ManifestPath
            Skip-TomlTrivia $Text $C $false
            if ($IsArrayTable) {
                if (($C.i + 1) -ge $Text.Length -or $Text[$C.i] -ne ']' -or $Text[$C.i + 1] -ne ']') {
                    throw "Expected ']]' closing array table header in $ManifestPath"
                }
                $C.i += 2
            }
            else {
                if ($C.i -ge $Text.Length -or $Text[$C.i] -ne ']') {
                    throw "Expected ']' closing table header in $ManifestPath"
                }
                $C.i++
            }
            Skip-TomlTrivia $Text $C $false
            if ($C.i -lt $Text.Length -and $Text[$C.i] -ne "`r" -and $Text[$C.i] -ne "`n") {
                throw "Trailing tokens after table header [$($TableSegs -join '.')] in $ManifestPath"
            }

            $CurrentAsset = $null
            $CurrentTableSegs = $TableSegs
            if (-not $IsArrayTable -and $TableSegs.Count -eq 1 -and (Test-OrdEq $TableSegs[0] 'packaging')) {
                if ($Policy.found) { throw "Duplicate [packaging] section in $ManifestPath" }
                $Policy.found = $true
            }
            elseif (Test-OrdEq $TableSegs[0] 'packaging') {
                throw "Unsupported packaging table/sub-table '$($TableSegs -join '.')' in $ManifestPath"
            }
            elseif (Test-OrdEq $TableSegs[0] 'webapp') {
                $Policy.has_webapp = $true
            }
            elseif ($IsArrayTable -and $TableSegs.Count -eq 1 -and (Test-OrdEq $TableSegs[0] 'assets')) {
                $CurrentAsset = @{ id = $null; relative_path = $null }
                [void]$Policy.assets.Add($CurrentAsset)
            }
            continue
        }

        $KeySegs = Read-TomlKeySegments $Text $C $ManifestPath
        Skip-TomlTrivia $Text $C $false
        if ($C.i -ge $Text.Length -or $Text[$C.i] -ne '=') {
            throw "Expected '=' after key '$($KeySegs -join '.')' in $ManifestPath"
        }
        $C.i++

        $InRoot = ($CurrentTableSegs.Count -eq 0)
        $InPackaging = ($CurrentTableSegs.Count -eq 1 -and (Test-OrdEq $CurrentTableSegs[0] 'packaging'))
        $InWebappRoot = ($CurrentTableSegs.Count -eq 1 -and (Test-OrdEq $CurrentTableSegs[0] 'webapp'))

        if ($InRoot -and (Test-OrdEq $KeySegs[0] 'packaging')) {
            throw "Top-level dotted/inline packaging assignment '$($KeySegs -join '.')' is not supported; use [packaging] table in $ManifestPath"
        }
        elseif ($InRoot -and (Test-OrdEq $KeySegs[0] 'webapp')) {
            $Policy.has_webapp = $true
            if ($KeySegs.Count -eq 2 -and (Test-OrdEq $KeySegs[1] 'cli_asset_id')) {
                $Policy.webapp_cli_asset_id = Read-TomlString $Text $C $ManifestPath
            }
            elseif ($KeySegs.Count -eq 1) {
                $InlineCli = Read-InlineWebappCliAssetId $Text $C $ManifestPath
                if (-not [string]::IsNullOrWhiteSpace($InlineCli)) {
                    $Policy.webapp_cli_asset_id = $InlineCli
                }
            }
            else {
                Skip-TomlValue $Text $C $ManifestPath
            }
        }
        elseif ($InRoot -and $KeySegs.Count -eq 1 -and (Test-OrdEq $KeySegs[0] 'id')) {
            $Policy.app_id = Read-TomlString $Text $C $ManifestPath
        }
        elseif ($InWebappRoot -and $KeySegs.Count -eq 1 -and (Test-OrdEq $KeySegs[0] 'cli_asset_id')) {
            $Policy.webapp_cli_asset_id = Read-TomlString $Text $C $ManifestPath
        }
        elseif ($null -ne $CurrentAsset -and $KeySegs.Count -eq 1 -and (Test-OrdEq $KeySegs[0] 'id')) {
            $CurrentAsset.id = Read-TomlString $Text $C $ManifestPath
        }
        elseif ($null -ne $CurrentAsset -and $KeySegs.Count -eq 1 -and (Test-OrdEq $KeySegs[0] 'relative_path')) {
            $CurrentAsset.relative_path = Read-TomlString $Text $C $ManifestPath
        }
        elseif ($InPackaging) {
            if ($KeySegs.Count -ne 1) {
                throw "Nested key '$($KeySegs -join '.')' is not allowed inside [packaging] in $ManifestPath"
            }
            $PkgKey = $KeySegs[0]
            if (Test-OrdEq $PkgKey 'requires_vc_runtime') {
                if (-not $SeenKeys.Add('requires_vc_runtime')) { throw "Duplicate [packaging].requires_vc_runtime in $ManifestPath" }
                $Policy.requires_vc_runtime = Read-TomlBool $Text $C $ManifestPath
            }
            elseif (Test-OrdEq $PkgKey 'disallow_native_libs') {
                if (-not $SeenKeys.Add('disallow_native_libs')) { throw "Duplicate [packaging].disallow_native_libs in $ManifestPath" }
                $Policy.disallow_native_libs = Read-TomlBool $Text $C $ManifestPath
            }
            elseif (Test-OrdEq $PkgKey 'vc_extra_rel_dir') {
                if (-not $SeenKeys.Add('vc_extra_rel_dir')) { throw "Duplicate [packaging].vc_extra_rel_dir in $ManifestPath" }
                $Val = Read-TomlString $Text $C $ManifestPath
                Assert-SafePackagingRelPath $Val 'vc_extra_rel_dir'
                $Policy.vc_extra_rel_dir = $Val
            }
            elseif (Test-OrdEq $PkgKey 'allowed_native_subtree') {
                if (-not $SeenKeys.Add('allowed_native_subtree')) { throw "Duplicate [packaging].allowed_native_subtree in $ManifestPath" }
                $Val = Read-TomlString $Text $C $ManifestPath
                Assert-SafePackagingRelPath $Val 'allowed_native_subtree'
                $Policy.allowed_native_subtree = $Val
            }
            elseif (Test-OrdEq $PkgKey 'required_notices') {
                if (-not $SeenKeys.Add('required_notices')) { throw "Duplicate [packaging].required_notices in $ManifestPath" }
                $Arr = Read-TomlStringArray $Text $C $ManifestPath
                $BuiltinRootNotices = New-Object 'System.Collections.Generic.HashSet[string]' ([StringComparer]::OrdinalIgnoreCase)
                foreach ($BuiltinName in @('NOTICE', 'neurodesk-pride.LICENSE', 'THIRD_PARTY_NOTICES.txt', 'PACKAGE-MANIFEST.txt')) {
                    [void]$BuiltinRootNotices.Add($BuiltinName)
                }
                $SeenNoticeSet = New-Object 'System.Collections.Generic.HashSet[string]' ([StringComparer]::OrdinalIgnoreCase)
                foreach ($Item in $Arr) {
                    Assert-SafePackagingRelPath $Item 'required_notices'
                    if ($BuiltinRootNotices.Contains($Item)) {
                        throw "Built-in root file '$Item' cannot stand in for an upstream license/notice in [packaging].required_notices ($ManifestPath)"
                    }
                    if (-not $SeenNoticeSet.Add($Item)) {
                        throw "Duplicate [packaging].required_notices entry '$Item' in $ManifestPath"
                    }
                    [void]$Policy.required_notices.Add($Item)
                }
            }
            else {
                throw "Unrecognized [packaging] key '$PkgKey' in $ManifestPath"
            }
        }
        else {
            Skip-TomlValue $Text $C $ManifestPath
        }

        Skip-TomlTrivia $Text $C $false
        if ($C.i -lt $Text.Length -and $Text[$C.i] -ne "`r" -and $Text[$C.i] -ne "`n") {
            throw "Trailing tokens after key '$($KeySegs -join '.')' in $ManifestPath"
        }
    }

    if ([string]::IsNullOrWhiteSpace($Policy.app_id)) {
        throw "Could not determine top-level app id from $ManifestPath"
    }
    if (-not $Policy.found) {
        throw "Missing required [packaging] section in $ManifestPath"
    }
    if ($Policy.disallow_native_libs -and ($Policy.requires_vc_runtime -or $Policy.vc_extra_rel_dir -or $Policy.allowed_native_subtree)) {
        throw "Contradictory [packaging] policy in ${ManifestPath}: disallow_native_libs = true forbids VC++ or native subtrees"
    }
    if ($Policy.vc_extra_rel_dir -and -not $Policy.requires_vc_runtime) {
        throw "Invalid [packaging] policy in ${ManifestPath}: vc_extra_rel_dir requires requires_vc_runtime = true"
    }
    if ($Policy.allowed_native_subtree -and $Policy.vc_extra_rel_dir) {
        $SubPrefix = $Policy.allowed_native_subtree + '/'
        if (-not (Test-OrdEq $Policy.vc_extra_rel_dir $Policy.allowed_native_subtree) -and -not $Policy.vc_extra_rel_dir.StartsWith($SubPrefix, [StringComparison]::Ordinal)) {
            throw "Invalid [packaging] policy in ${ManifestPath}: vc_extra_rel_dir '$($Policy.vc_extra_rel_dir)' must lie inside allowed_native_subtree '$($Policy.allowed_native_subtree)'"
        }
    }
    if ($Policy.has_webapp) {
        $HasDcmNotice = @($Policy.required_notices | Where-Object { [String]::Equals($_, 'dcm2niix.LICENSE', [StringComparison]::Ordinal) }).Count -gt 0
        if (-not $HasDcmNotice) {
            throw "Invalid [packaging] policy in ${ManifestPath}: [webapp] bundles must declare 'dcm2niix.LICENSE' in required_notices"
        }
        if ([string]::IsNullOrWhiteSpace($Policy.webapp_cli_asset_id)) {
            throw "Invalid [packaging] policy in ${ManifestPath}: [webapp] bundles must declare webapp.cli_asset_id"
        }
        $CliAsset = $null
        foreach ($Asset in $Policy.assets) {
            if ($null -ne $Asset.id -and (Test-OrdEq $Asset.id $Policy.webapp_cli_asset_id)) {
                $CliAsset = $Asset
                break
            }
        }
        if ($null -eq $CliAsset -or [string]::IsNullOrWhiteSpace($CliAsset.relative_path)) {
            throw "Invalid [packaging] policy in ${ManifestPath}: webapp.cli_asset_id '$($Policy.webapp_cli_asset_id)' not found in [[assets]]"
        }
        $CliRel = $CliAsset.relative_path
        $LastSlash = $CliRel.LastIndexOf('/')
        if ($LastSlash -gt 0) {
            $CliDirPrefix = $CliRel.Substring(0, $LastSlash + 1)
            $HasCliNotice = @($Policy.required_notices | Where-Object { $_.StartsWith($CliDirPrefix, [StringComparison]::Ordinal) }).Count -gt 0
            if (-not $HasCliNotice) {
                throw "Invalid [packaging] policy in ${ManifestPath}: [webapp] bundles must declare at least one upstream license/notice under '$CliDirPrefix' in required_notices"
            }
        }
        else {
            $HasUpstreamNotice = @($Policy.required_notices | Where-Object { -not [String]::Equals($_, 'dcm2niix.LICENSE', [StringComparison]::Ordinal) }).Count -gt 0
            if (-not $HasUpstreamNotice) {
                throw "Invalid [packaging] policy in ${ManifestPath}: [webapp] bundles must declare at least one upstream license/notice beyond 'dcm2niix.LICENSE' in required_notices"
            }
        }
    }
    if ($Policy.allowed_native_subtree) {
        $SubNoticePrefix = $Policy.allowed_native_subtree + '/'
        $HasSubNotice = @($Policy.required_notices | Where-Object { $_.StartsWith($SubNoticePrefix, [StringComparison]::Ordinal) }).Count -gt 0
        if (-not $HasSubNotice) {
            throw "Invalid [packaging] policy in ${ManifestPath}: allowed_native_subtree '$($Policy.allowed_native_subtree)' requires at least one upstream notice under '$SubNoticePrefix' in required_notices"
        }
    }
    return $Policy
}

$PackagingPolicy = Read-PackagingPolicy $AppManifestPath
$BundleAppId = $PackagingPolicy.app_id
$AllowedDllSubtree = $null
$AllowedVcDirs = New-Object 'System.Collections.Generic.HashSet[string]' ([StringComparer]::Ordinal)
$RequiredVcDirs = New-Object 'System.Collections.Generic.HashSet[string]' ([StringComparer]::Ordinal)
$DisallowAllNativeLibraries = [bool]$PackagingPolicy.disallow_native_libs
$RequiredExtraNotices = @($PackagingPolicy.required_notices | ForEach-Object { $_.Replace('/', [IO.Path]::DirectorySeparatorChar) })

if (-not $DisallowAllNativeLibraries) {
    [void]$AllowedVcDirs.Add($PackageDir)
    if ($PackagingPolicy.requires_vc_runtime) {
        [void]$RequiredVcDirs.Add($PackageDir)
    }
    if (-not [string]::IsNullOrWhiteSpace($PackagingPolicy.allowed_native_subtree)) {
        $SubDirRel = $PackagingPolicy.allowed_native_subtree.Replace('/', [IO.Path]::DirectorySeparatorChar)
        $AllowedDllSubtree = (Join-Path $PackageDir $SubDirRel) + [IO.Path]::DirectorySeparatorChar
    }
    if (-not [string]::IsNullOrWhiteSpace($PackagingPolicy.vc_extra_rel_dir)) {
        $ExtraVcRel = $PackagingPolicy.vc_extra_rel_dir.Replace('/', [IO.Path]::DirectorySeparatorChar)
        $ExtraVcDir = Join-Path $PackageDir $ExtraVcRel
        [void]$AllowedVcDirs.Add($ExtraVcDir)
        [void]$RequiredVcDirs.Add($ExtraVcDir)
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
# Zero-DLL WASM bundles (e.g. `n4`, `brainchop`, `degibbs`) reject ALL .dll and .node files outright.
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
    # An untouched upstream neurodesk/webapps portable subtree carries its own manifest.json,
    # PE-imported VC++ runtime DLLs (at minimum msvcp140.dll and vcruntime140.dll), and
    # licenses/microsoft-visual-cpp-runtime/README.txt.
    $UpstreamSubtree = (-not [string]::IsNullOrEmpty($AllowedDllSubtree)) `
        -and $VcDir.StartsWith($AllowedDllSubtree.TrimEnd([IO.Path]::DirectorySeparatorChar), [StringComparison]::OrdinalIgnoreCase) `
        -and (Test-Path -LiteralPath (Join-Path ($AllowedDllSubtree.TrimEnd([IO.Path]::DirectorySeparatorChar)) 'manifest.json') -PathType Leaf)
    $CheckedDlls = if ($UpstreamSubtree) { @('msvcp140.dll', 'vcruntime140.dll') } else { $VcRuntimeDllNames }
    foreach ($RequiredDll in $CheckedDlls) {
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
    $UpstreamNoticePath = if ($UpstreamSubtree) {
        Join-Path ($AllowedDllSubtree.TrimEnd([IO.Path]::DirectorySeparatorChar)) (Join-Path 'licenses' (Join-Path 'microsoft-visual-cpp-runtime' 'README.txt'))
    } else { $null }
    $HasUpstreamNotice = (-not [string]::IsNullOrEmpty($UpstreamNoticePath)) -and (@($ActualFiles | Where-Object {
        [String]::Equals($_.FullName, $UpstreamNoticePath, [StringComparison]::OrdinalIgnoreCase) -and $_.Length -gt 0
    }).Count -gt 0)
    if ($VcNotice.Count -eq 0 -and -not $HasUpstreamNotice) {
        throw "Bundled Visual C++ runtime DLLs require non-empty VC_REDIST_NOTICE.txt in $VcDir"
    }
}

Write-Host "Verified $($Entries.Count) bundled files against BUNDLE-MANIFEST.txt"
