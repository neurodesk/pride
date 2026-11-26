param(
    [Parameter(Mandatory = $true)]
    [string]$Bundle
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$Root = (Resolve-Path -LiteralPath $Bundle).Path
$RootWithSep = $Root.TrimEnd('\', '/') + [IO.Path]::DirectorySeparatorChar
$ManifestFile = Join-Path $Root 'BUNDLE-MANIFEST.txt'
if (-not (Test-Path -LiteralPath $ManifestFile)) {
    throw "BUNDLE-MANIFEST.txt not found under $Root"
}

function Resolve-ConfinedPath([string]$RelPath) {
    if ([string]::IsNullOrWhiteSpace($RelPath) -or [IO.Path]::IsPathRooted($RelPath)) {
        throw "Manifest path must be relative: $RelPath"
    }
    foreach ($seg in ($RelPath -split '[\\/]')) {
        if ($seg -eq '' -or $seg -eq '.' -or $seg -eq '..') {
            throw "Unsafe path segment in manifest entry: $RelPath"
        }
    }
    $Full = [IO.Path]::GetFullPath((Join-Path $Root $RelPath))
    if (-not $Full.StartsWith($RootWithSep, [StringComparison]::OrdinalIgnoreCase)) {
        throw "Manifest path escapes bundle root: $RelPath"
    }
    return $Full
}

$Entries = @{}
$InTable = $false
foreach ($Line in Get-Content -LiteralPath $ManifestFile) {
    if ($Line -eq 'SHA-256  path') { $InTable = $true; continue }
    if (-not $InTable -or [string]::IsNullOrWhiteSpace($Line)) { continue }
    if ($Line -notmatch '^([0-9A-Fa-f]{64})  (.+)$') {
        throw "Malformed manifest line: $Line"
    }
    $Hash = $Matches[1].ToUpperInvariant()
    $Rel  = $Matches[2]
    $null = Resolve-ConfinedPath $Rel
    if ($Entries.ContainsKey($Rel)) {
        throw "Duplicate manifest entry: $Rel"
    }
    $Entries[$Rel] = $Hash
}

if ($Entries.Count -eq 0) {
    throw "No file entries found in $ManifestFile"
}

$ActualFiles = Get-ChildItem -LiteralPath $Root -Recurse -File -Force |
    Where-Object { $_.FullName -ne $ManifestFile } |
    ForEach-Object { $_.FullName.Substring($RootWithSep.Length) }

foreach ($Rel in $Entries.Keys) {
    $Full = Resolve-ConfinedPath $Rel
    if (-not (Test-Path -LiteralPath $Full)) { throw "Missing bundled file: $Rel" }
    $Actual = (Get-FileHash -LiteralPath $Full -Algorithm SHA256).Hash.ToUpperInvariant()
    if ($Actual -ne $Entries[$Rel]) {
        throw "SHA-256 mismatch for ${Rel}: expected $($Entries[$Rel]), got $Actual"
    }
}

foreach ($Rel in $ActualFiles) {
    if (-not $Entries.ContainsKey($Rel)) {
        throw "Unexpected file not listed in BUNDLE-MANIFEST.txt: $Rel"
    }
}

Write-Host "Verified $($Entries.Count) bundled files against BUNDLE-MANIFEST.txt"
