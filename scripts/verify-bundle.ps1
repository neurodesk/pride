param(
    [Parameter(Mandatory = $true)]
    [string]$Bundle
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$Root = (Resolve-Path $Bundle).Path
$ManifestFile = Join-Path $Root 'BUNDLE-MANIFEST.txt'
if (-not (Test-Path $ManifestFile)) {
    throw "BUNDLE-MANIFEST.txt not found under $Root"
}

$Entries = @{}
$InTable = $false
foreach ($Line in Get-Content $ManifestFile) {
    if ($Line -eq 'SHA-256  path') { $InTable = $true; continue }
    if (-not $InTable -or [string]::IsNullOrWhiteSpace($Line)) { continue }
    if ($Line -notmatch '^([0-9A-Fa-f]{64})  (.+)$') {
        throw "Malformed manifest line: $Line"
    }
    $Entries[$Matches[2]] = $Matches[1].ToUpperInvariant()
}

if ($Entries.Count -eq 0) {
    throw "No file entries found in $ManifestFile"
}

$ActualFiles = Get-ChildItem $Root -Recurse -File -Force |
    Where-Object { $_.FullName -ne $ManifestFile } |
    ForEach-Object { $_.FullName.Substring($Root.Length + 1) }

foreach ($Rel in $Entries.Keys) {
    $Full = Join-Path $Root $Rel
    if (-not (Test-Path $Full)) { throw "Missing bundled file: $Rel" }
    $Actual = (Get-FileHash $Full -Algorithm SHA256).Hash.ToUpperInvariant()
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
