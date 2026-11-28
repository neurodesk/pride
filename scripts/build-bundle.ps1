param(
    [Parameter(Mandatory = $true)]
    [ValidateSet('probe', 'qsmxt', 'synthseg', 'synthsr', 'flames', 'n4', 'brainchop', 'qiba-msk')]
    [string]$App,
    [string]$OutDir = "dist\neurodesk-pride-$App",
    [string]$RunnerExe = "target\release\pride-runner.exe",
    [string]$VcRuntimeDir,
    [string]$VcRuntimeChecksums,
    [string]$ModelPath,
    [string]$ModelSha256,
    [string]$ParityFixture,
    [string]$DownloadCacheDir,
    [string]$Zip,
    [switch]$SkipRamCheck,
    [switch]$Force
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

Add-Type -AssemblyName System.IO.Compression.FileSystem

$RunningOnLinux = [bool](Get-Variable -Name IsLinux -ValueOnly -ErrorAction SilentlyContinue)
if ($RunningOnLinux -and -not ('PrideBundleNativeRename' -as [type])) {
    Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;

public static class PrideBundleNativeRename
{
    private const int AT_FDCWD = -100;
    private const uint RENAME_NOREPLACE = 1;

    [DllImport("libc", EntryPoint = "renameat2", SetLastError = true)]
    private static extern int RenameAt2(int oldDirFd, string oldPath, int newDirFd, string newPath, uint flags);

    public static void MoveNoReplace(string source, string destination)
    {
        if (RenameAt2(AT_FDCWD, source, AT_FDCWD, destination, RENAME_NOREPLACE) != 0)
        {
            int err = Marshal.GetLastWin32Error();
            throw new System.IO.IOException(
                string.Format("Atomic rename '{0}' -> '{1}' failed: {2}", source, destination, new Win32Exception(err).Message),
                err);
        }
    }
}
'@
}

function Move-PathNoReplace([string]$Source, [string]$Destination) {
    if ($RunningOnLinux) {
        [PrideBundleNativeRename]::MoveNoReplace($Source, $Destination)
    }
    elseif (Test-Path -LiteralPath $Source -PathType Container) {
        [IO.Directory]::Move($Source, $Destination)
    }
    else {
        [IO.File]::Move($Source, $Destination)
    }
}

function Resolve-PSProviderPath([string]$RawPath) {
    $Resolved = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($RawPath)
    if ($RunningOnLinux) {
        $Resolved = [regex]::Replace($Resolved, '/+', '/')
    }
    $Resolved = [IO.Path]::GetFullPath($Resolved)
    if ($RunningOnLinux) {
        $Resolved = [regex]::Replace($Resolved, '/+', '/')
    }
    $Root = [IO.Path]::GetPathRoot($Resolved)
    if (-not [string]::IsNullOrEmpty($Root) -and $Resolved.Length -gt $Root.Length) {
        return $Resolved.TrimEnd('\', '/')
    }
    return $Resolved
}

function Assert-NoReparsePointInPath([string]$FullPath, [string]$Label) {
    $Root = [IO.Path]::GetPathRoot($FullPath)
    if ([string]::IsNullOrEmpty($Root)) {
        throw "Could not determine root for ${Label}: $FullPath"
    }
    $Remainder = $FullPath.Substring($Root.Length)
    $Segments = @($Remainder -split '[\\/]' | Where-Object { -not [string]::IsNullOrEmpty($_) })
    $Current = $Root
    foreach ($Seg in $Segments) {
        $Current = Join-Path $Current $Seg
        if (Test-Path -LiteralPath $Current) {
            $Item = Get-Item -LiteralPath $Current -Force
            if (($Item.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
                throw "Symbolic link or junction refused in $Label path component: $Current"
            }
        }
    }
}

function Get-PinnedDownload([string]$Url, [string]$ExpectedSha256, [string]$CacheDir, [string]$FileName, [string]$PrivateDest) {
    Assert-NoReparsePointInPath $CacheDir 'download cache directory'
    [void][IO.Directory]::CreateDirectory($CacheDir)
    $Cached = Join-Path $CacheDir $FileName
    Assert-NoReparsePointInPath $Cached "cached download $FileName"
    $ExpectedUpper = $ExpectedSha256.ToUpperInvariant()
    if (-not (Test-Path -LiteralPath $Cached -PathType Leaf) `
        -or (Get-FileHash -LiteralPath $Cached -Algorithm SHA256).Hash.ToUpperInvariant() -ne $ExpectedUpper) {
        Write-Host "Downloading $Url"
        $Tmp = Join-Path $CacheDir ('.dl-' + [Guid]::NewGuid().ToString('N'))
        try {
            Invoke-WebRequest -Uri $Url -OutFile $Tmp
            $Actual = (Get-FileHash -LiteralPath $Tmp -Algorithm SHA256).Hash.ToUpperInvariant()
            if ($Actual -ne $ExpectedUpper) {
                throw "SHA-256 mismatch for ${Url}: expected $ExpectedUpper, got $Actual"
            }
            if (Test-Path -LiteralPath $Cached) { Remove-Item -LiteralPath $Cached -Force }
            [IO.File]::Move($Tmp, $Cached)
        }
        finally {
            if (Test-Path -LiteralPath $Tmp) { Remove-Item -LiteralPath $Tmp -Force }
        }
    }
    # Copy from the shared cache into our private staging area and verify SHA-256 on the private
    # copy so another process cannot swap the cached file between verification and extraction.
    $PrivateParent = Split-Path -Parent $PrivateDest
    [void][IO.Directory]::CreateDirectory($PrivateParent)
    Assert-NoReparsePointInPath $PrivateDest "private staged download $FileName"
    Copy-Item -LiteralPath $Cached -Destination $PrivateDest -Force
    $Verified = (Get-FileHash -LiteralPath $PrivateDest -Algorithm SHA256).Hash.ToUpperInvariant()
    if ($Verified -ne $ExpectedUpper) {
        throw "SHA-256 mismatch for staged download ${PrivateDest}: expected $ExpectedUpper, got $Verified"
    }
    return $PrivateDest
}

function Assert-MicrosoftAuthenticode([string]$FilePath) {
    if ($RunningOnLinux) { return }
    $Sig = Get-AuthenticodeSignature -LiteralPath $FilePath
    if ($Sig.Status -ne 'Valid') {
        throw "Authenticode signature check failed for ${FilePath}: Status=$($Sig.Status) ($($Sig.StatusMessage))"
    }
    $Subject = if ($Sig.SignerCertificate) { $Sig.SignerCertificate.Subject } else { '' }
    $AllowedCn = $Subject -match '(^|,\s*)CN=(Microsoft Corporation|Microsoft Windows Software Compatibility Publisher|Microsoft Windows)(,|$)'
    $AllowedOrg = $Subject -match '(^|,\s*)O=Microsoft Corporation(,|$)'
    if (-not ($AllowedCn -and $AllowedOrg)) {
        throw "Unexpected Authenticode signer for ${FilePath}: '$Subject' (expected a valid Microsoft Corporation Authenticode certificate)"
    }
}

function Assert-ValidParityFixture([string]$FixturePath, [string]$ExpectedModelSha256) {
    $RawText = Get-Content -LiteralPath $FixturePath -Raw -Encoding UTF8
    if ([string]::IsNullOrWhiteSpace($RawText)) {
        throw "DOSMA parity fixture is empty: $FixturePath"
    }
    if (-not $RawText.TrimStart().StartsWith('{')) {
        throw "DOSMA parity fixture '$FixturePath' must be a JSON object"
    }
    try {
        $Doc = $RawText | ConvertFrom-Json -ErrorAction Stop
    }
    catch {
        throw "DOSMA parity fixture '$FixturePath' is not valid JSON: $($_.Exception.Message)"
    }
    if ($null -eq $Doc -or $Doc -is [Array] -or $Doc -is [string] -or $Doc -is [ValueType]) {
        throw "DOSMA parity fixture '$FixturePath' must be a JSON object"
    }
    $Props = @($Doc.PSObject.Properties.Name)
    foreach ($Required in @('schema_version', 'model_sha256', 'status', 'rust_tract_onnx_verified', 'min_cartilage_dice')) {
        if ($Props -notcontains $Required) {
            throw "DOSMA parity fixture '$FixturePath' is missing required field '$Required'"
        }
    }
    $SchemaVer = $Doc.schema_version
    if (($SchemaVer -isnot [int] -and $SchemaVer -isnot [long]) -or $SchemaVer -lt 1) {
        throw "DOSMA parity fixture '$FixturePath' schema_version must be an integer >= 1, got '$SchemaVer'"
    }
    $FixtureSha = $Doc.model_sha256
    if ($FixtureSha -isnot [string] -or $FixtureSha -notmatch '^[0-9A-Fa-f]{64}$' `
        -or -not [String]::Equals($FixtureSha, $ExpectedModelSha256, [StringComparison]::OrdinalIgnoreCase)) {
        throw "DOSMA parity fixture '$FixturePath' model_sha256 '$FixtureSha' does not match expected model SHA-256 '$ExpectedModelSha256'"
    }
    $Status = $Doc.status
    if ($Status -isnot [string] -or -not [String]::Equals($Status, 'passed', [StringComparison]::Ordinal)) {
        throw "DOSMA parity fixture '$FixturePath' status must be literal string 'passed', got '$Status'"
    }
    $RustVerified = $Doc.rust_tract_onnx_verified
    if ($RustVerified -isnot [bool] -or -not $RustVerified) {
        throw "DOSMA parity fixture '$FixturePath' must record literal boolean rust_tract_onnx_verified = true"
    }
    $RawDice = $Doc.min_cartilage_dice
    if ($RawDice -isnot [double] -and $RawDice -isnot [decimal] -and $RawDice -isnot [int] -and $RawDice -isnot [long]) {
        throw "DOSMA parity fixture '$FixturePath' min_cartilage_dice must be a JSON number, got '$RawDice'"
    }
    $MinDice = [double]$RawDice
    if ([double]::IsNaN($MinDice) -or [double]::IsInfinity($MinDice) -or $MinDice -lt 0.99 -or $MinDice -gt 1.0) {
        throw "DOSMA parity fixture '$FixturePath' min_cartilage_dice ($MinDice) must lie in [0.99, 1.0]"
    }
}

# Pinned upstream release coordinates (all verified by SHA-256).
$QsmxtZipUrl         = 'https://github.com/QSMxT/QSMxT/releases/download/v9.22.0/qsmxt-v9.22.0-x86_64-pc-windows-msvc.zip'
$QsmxtZipSha256      = 'E96453C89C70FC5404394C6D3967B660CD539793FFCDB5993BB446D4D3A64DA8'
$QsmxtLicenseUrl     = 'https://raw.githubusercontent.com/QSMxT/QSMxT/v9.22.0/LICENSE'
$QsmxtLicenseSha256  = '3972DC9744F6499F0F9B2DBF76696F2AE7AD8AF9B23DDE66D6AF86C9DFB36986'

$Dcm2niixZipUrl      = 'https://github.com/rordenlab/dcm2niix/releases/download/v1.0.20261029/dcm2niix_win.zip'
$Dcm2niixZipSha256   = '71AB03724075C2BF95841588A12EFA64C89AFF5CC52A36B04D40AC378E9C31FD'
$Dcm2niixLicUrl      = 'https://raw.githubusercontent.com/rordenlab/dcm2niix/v1.0.20261029/license.txt'
$Dcm2niixLicSha256   = 'BB1452A7FB8F9CD740C4E589DA43F2853490E7D251CED3CFE985E535B7EC39FC'

$OrtBindingSubPath   = Join-Path 'app' (Join-Path 'node_modules' (Join-Path 'onnxruntime-node' (Join-Path 'bin' (Join-Path 'napi-v6' (Join-Path 'win32' 'x64')))))
$WebappBundles = @{
    'synthseg' = @{
        ZipUrl            = 'https://github.com/neurodesk/webapps/releases/download/synthseg-v0.11.20261119/synthseg-0.11.20261119-windows-x64.zip'
        ZipSha256         = 'AF03FCFFD3D33195AB3B880D805A34C65FD35EDF5A5644B24A6E9C235677E509'
        CacheFileName     = 'synthseg-0.11.20261119-windows-x64.zip'
        Layout            = 'single-top-dir'
        SubDir            = 'synthseg'
        EntryExe          = 'synthseg.exe'
        RequiresVcRuntime = $true
        ExtraVcRelDir     = Join-Path 'synthseg' $OrtBindingSubPath
    }
    'synthsr' = @{
        ZipUrl            = 'https://github.com/neurodesk/webapps/releases/download/synthsr-v0.6.20261119/synthsr-0.6.20261119-windows-x64.zip'
        ZipSha256         = '3E636950977B7D44CFF73503EA2A976DD976648C0F9D7584B40C0EB1ACE90F5E'
        CacheFileName     = 'synthsr-0.6.20261119-windows-x64.zip'
        Layout            = 'flat'
        SubDir            = 'synthsr'
        EntryExe          = 'synthsr.exe'
        RequiresVcRuntime = $true
        ExtraVcRelDir     = 'synthsr'
    }
    'flames' = @{
        ZipUrl            = 'https://github.com/neurodesk/webapps/releases/download/white-matter-lesions-v0.5.20261119/flames-0.5.20261119-windows-x64.zip'
        ZipSha256         = 'DAD004D70D631D667C3A8C1303F05D8007840B7E9C6B3F6AC8F63563A6EA715E'
        CacheFileName     = 'flames-0.5.20261119-windows-x64.zip'
        Layout            = 'single-top-dir'
        SubDir            = 'flames'
        EntryExe          = 'flames.exe'
        RequiresVcRuntime = $true
        ExtraVcRelDir     = Join-Path 'flames' $OrtBindingSubPath
    }
    'n4' = @{
        ZipUrl            = 'https://github.com/neurodesk/webapps/releases/download/n4-v0.6.20261119/n4-0.6.20261119-windows-x64.zip'
        ZipSha256         = 'B694286D4C8AABBD593426DC7E415EB82ECF1A35D81270220FBACB8B9463A4BA'
        CacheFileName     = 'n4-0.6.20261119-windows-x64.zip'
        Layout            = 'single-top-dir'
        SubDir            = 'n4'
        EntryExe          = 'n4.exe'
        RequiresVcRuntime = $false
        ExtraVcRelDir     = $null
    }
    'brainchop' = @{
        ZipUrl            = 'https://github.com/neurodesk/webapps/releases/download/brainchop-v0.1.20261124/brainchop-0.1.20261124-windows-x64.zip'
        ZipSha256         = 'CE1157A4FC7CBD2657AAD4773AA359E5B12FF3215D95A1717EF002809F009795'
        CacheFileName     = 'brainchop-0.1.20261124-windows-x64.zip'
        Layout            = 'single-top-dir'
        SubDir            = 'brainchop'
        EntryExe          = 'brainchop.exe'
        RequiresVcRuntime = $false
        ExtraVcRelDir     = $null
    }
}

# Resolve every path once against PowerShell's current filesystem location (never process CWD).
$OutDirFull = Resolve-PSProviderPath $OutDir
$RunnerExeFull = Resolve-PSProviderPath $RunnerExe
$AppDirFull = Resolve-PSProviderPath (Join-Path 'apps' $App)
$ManifestPathFull = Join-Path $AppDirFull 'app.toml'
$PerlLaunchFull = Resolve-PSProviderPath (Join-Path 'perl' 'pride-launch.pl')
$LicenseFull = Resolve-PSProviderPath 'LICENSE'
$NoticeFull = Resolve-PSProviderPath 'NOTICE'
$NoticesFull = Resolve-PSProviderPath 'THIRD_PARTY_NOTICES.txt'
$ZipFull = if ($Zip) { Resolve-PSProviderPath $Zip } else { $null }
$VcRuntimeDirFull = if ($VcRuntimeDir) { Resolve-PSProviderPath $VcRuntimeDir } else { $null }
$VcRuntimeChecksumsFull = if ($VcRuntimeChecksums) { Resolve-PSProviderPath $VcRuntimeChecksums } else { $null }
$ModelPathFull = if ($ModelPath) { Resolve-PSProviderPath $ModelPath } else { $null }
$CacheDirFull = if ($DownloadCacheDir) { Resolve-PSProviderPath $DownloadCacheDir } else { Join-Path ([IO.Path]::GetTempPath()) 'neurodesk-pride-downloads' }

Assert-NoReparsePointInPath $RunnerExeFull 'runner executable'
if (-not (Test-Path -LiteralPath $RunnerExeFull -PathType Leaf)) {
    throw "Runner executable not found: $RunnerExe (run: cargo build --release --locked)"
}
Assert-NoReparsePointInPath $ManifestPathFull 'app manifest'
if (-not (Test-Path -LiteralPath $ManifestPathFull -PathType Leaf)) {
    throw "App manifest not found: $ManifestPathFull"
}
$XmlFiles = @(Get-ChildItem -LiteralPath $AppDirFull -Filter '*.xml')
if ($XmlFiles.Count -ne 1) {
    throw "Expected exactly one PRIDE XML file in $AppDirFull; found $($XmlFiles.Count)"
}
Assert-NoReparsePointInPath $XmlFiles[0].FullName 'PRIDE XML'
Assert-NoReparsePointInPath $PerlLaunchFull 'Perl launcher'
Assert-NoReparsePointInPath $LicenseFull 'license file'
Assert-NoReparsePointInPath $NoticeFull 'notice file'
Assert-NoReparsePointInPath $NoticesFull 'third-party notices'
if (-not (Test-Path -LiteralPath $NoticesFull -PathType Leaf)) {
    throw "Required third-party notices file not found: $NoticesFull"
}
if (-not (Test-Path -LiteralPath $NoticeFull -PathType Leaf)) {
    throw "Required NOTICE file not found: $NoticeFull"
}
if ($ZipFull) {
    Assert-NoReparsePointInPath $ZipFull 'zip archive'
    $PathCmp = if ($RunningOnLinux) { [StringComparison]::Ordinal } else { [StringComparison]::OrdinalIgnoreCase }
    $OutDirWithSep = $OutDirFull.TrimEnd('\', '/') + [IO.Path]::DirectorySeparatorChar
    if ([String]::Equals($ZipFull, $OutDirFull, $PathCmp) `
        -or $ZipFull.StartsWith($OutDirWithSep, $PathCmp)) {
        throw "-Zip path '$Zip' must not be inside -OutDir '$OutDir' (placing an archive inside the bundle directory would invalidate BUNDLE-MANIFEST.txt verification)"
    }
}

if ((Test-Path -LiteralPath $OutDirFull) -and -not $Force) {
    throw "Output directory '$OutDir' already exists; pass -Force to replace it"
}
if ($ZipFull -and (Test-Path -LiteralPath $ZipFull) -and -not $Force) {
    throw "Zip archive '$Zip' already exists; pass -Force to overwrite it"
}

if ($App -eq 'qiba-msk') {
    if ([string]::IsNullOrWhiteSpace($ModelPathFull)) {
        throw "-App qiba-msk requires -ModelPath pointing to the exported models/goyal_sagittal.onnx file (see scripts/export-goyal-sagittal-onnx.py)"
    }
    Assert-NoReparsePointInPath $ModelPathFull 'ONNX model'
    if (-not (Test-Path -LiteralPath $ModelPathFull -PathType Leaf)) {
        throw "ONNX model not found: $ModelPath"
    }
    if ([string]::IsNullOrWhiteSpace($ModelSha256) -or $ModelSha256 -notmatch '^[0-9A-Fa-f]{64}$') {
        throw "-App qiba-msk requires explicit -ModelSha256 (64 hex characters) to pin models/goyal_sagittal.onnx"
    }
    if ([string]::IsNullOrWhiteSpace($ParityFixture)) {
        throw "-App qiba-msk bundle release is gated on a verified DOSMA Python parity fixture: pass -ParityFixture pointing to the reviewed golden parity report JSON"
    }
    $ParityFixtureFull = Resolve-PSProviderPath $ParityFixture
    Assert-NoReparsePointInPath $ParityFixtureFull 'DOSMA parity fixture'
    if (-not (Test-Path -LiteralPath $ParityFixtureFull -PathType Leaf)) {
        throw "DOSMA parity fixture not found: $ParityFixture"
    }
    Assert-ValidParityFixture -FixturePath $ParityFixtureFull -ExpectedModelSha256 $ModelSha256
}

# Validate all VC++ runtime inputs and pinned checksums BEFORE mutating any output path.
$MinimumVcRuntime = [version]'14.40.0.0'
$VcDlls = @(
    'msvcp140.dll', 'msvcp140_1.dll', 'msvcp140_2.dll',
    'msvcp140_atomic_wait.dll', 'msvcp140_codecvt_ids.dll',
    'vcruntime140.dll', 'vcruntime140_1.dll', 'concrt140.dll'
)
$VcNoticeName = 'VC_REDIST_NOTICE.txt'
$ExpectedVcFiles = @($VcDlls + $VcNoticeName)
$PinnedVcHashes = New-Object 'System.Collections.Generic.Dictionary[string,string]' ([StringComparer]::OrdinalIgnoreCase)

if ($VcRuntimeChecksumsFull -and [string]::IsNullOrWhiteSpace($VcRuntimeDirFull)) {
    throw "-VcRuntimeChecksums requires -VcRuntimeDir"
}

$AppRequiresVcRuntime = ($App -eq 'qsmxt') -or ($WebappBundles.ContainsKey($App) -and $WebappBundles[$App].RequiresVcRuntime)
if ($AppRequiresVcRuntime -and [string]::IsNullOrWhiteSpace($VcRuntimeDirFull)) {
    throw "-App $App requires pinned Visual C++ 14.40+ runtime DLLs: pass -VcRuntimeDir and -VcRuntimeChecksums (stage via ./scripts/export-vc-runtime.ps1 -FromPinnedRedist)"
}
if (($App -in @('n4', 'brainchop')) -and -not [string]::IsNullOrWhiteSpace($VcRuntimeDirFull)) {
    throw "-App $App is a zero-DLL WASM bundle and must not be built with -VcRuntimeDir"
}

if ($VcRuntimeDirFull) {
    if ([string]::IsNullOrWhiteSpace($VcRuntimeChecksumsFull)) {
        throw "-VcRuntimeChecksums (pinned SHA-256 manifest covering all 8 VC++ runtime DLLs and VC_REDIST_NOTICE.txt) is required when -VcRuntimeDir is set"
    }
    if (-not (Test-Path -LiteralPath $VcRuntimeDirFull -PathType Container)) {
        throw "VC++ runtime directory not found: $VcRuntimeDir"
    }
    if (-not (Test-Path -LiteralPath $VcRuntimeChecksumsFull -PathType Leaf)) {
        throw "VC++ runtime checksum manifest not found: $VcRuntimeChecksums"
    }
    Assert-NoReparsePointInPath $VcRuntimeDirFull 'VC++ runtime directory'
    Assert-NoReparsePointInPath $VcRuntimeChecksumsFull 'VC++ runtime checksum manifest'

    $ExpectedSet = New-Object 'System.Collections.Generic.HashSet[string]' ([StringComparer]::OrdinalIgnoreCase)
    foreach ($Name in $ExpectedVcFiles) { [void]$ExpectedSet.Add($Name) }

    foreach ($Line in Get-Content -LiteralPath $VcRuntimeChecksumsFull) {
        $Trimmed = $Line.Trim()
        if ([string]::IsNullOrWhiteSpace($Trimmed) -or $Trimmed.StartsWith('#')) { continue }
        if ($Trimmed -notmatch '^([0-9A-Fa-f]{64})  ([A-Za-z0-9_.-]+)$') {
            throw "Malformed line in VC++ runtime checksum manifest ${VcRuntimeChecksums}: $Line"
        }
        $Hash = $Matches[1].ToUpperInvariant()
        $FileName = $Matches[2]
        if (-not $ExpectedSet.Contains($FileName)) {
            throw "Unexpected file '$FileName' in VC++ runtime checksum manifest $VcRuntimeChecksums"
        }
        if ($PinnedVcHashes.ContainsKey($FileName)) {
            throw "Duplicate entry '$FileName' in VC++ runtime checksum manifest $VcRuntimeChecksums"
        }
        $PinnedVcHashes[$FileName] = $Hash
    }
    foreach ($Name in $ExpectedVcFiles) {
        if (-not $PinnedVcHashes.ContainsKey($Name)) {
            throw "Missing pinned SHA-256 entry for '$Name' in $VcRuntimeChecksums"
        }
    }
    foreach ($FileName in $ExpectedVcFiles) {
        $SrcPath = Join-Path $VcRuntimeDirFull $FileName
        if (-not (Test-Path -LiteralPath $SrcPath -PathType Leaf)) {
            throw "Required VC++ runtime file not found: $SrcPath"
        }
        Assert-NoReparsePointInPath $SrcPath "VC++ runtime input $FileName"
    }
}

& $RunnerExeFull validate-manifest --manifest $ManifestPathFull
if ($LASTEXITCODE -ne 0) { throw "Manifest validation failed for $ManifestPathFull" }
& $RunnerExeFull check-xml --manifest $ManifestPathFull --xml $XmlFiles[0].FullName
if ($LASTEXITCODE -ne 0) { throw "PRIDE XML is out of sync with $ManifestPathFull" }

$InstallDirMatch = Select-String -LiteralPath $ManifestPathFull -Pattern '^\s*install_dir\s*=\s*"([^"]+)"' | Select-Object -First 1
if (-not $InstallDirMatch) { throw "Could not find install_dir in $ManifestPathFull" }
$InstallDirName = $InstallDirMatch.Matches[0].Groups[1].Value

# Build and verify everything inside a private staging directory before touching $OutDirFull.
$OutParent = Split-Path -Parent $OutDirFull
if ([string]::IsNullOrEmpty($OutParent)) { $OutParent = Resolve-PSProviderPath '.' }
Assert-NoReparsePointInPath $OutParent 'output parent directory'
Assert-NoReparsePointInPath $OutDirFull 'output directory'
[void][IO.Directory]::CreateDirectory($OutParent)
$StageDir = Join-Path $OutParent ('.stage-' + [Guid]::NewGuid().ToString('N'))
$BackupDir = Join-Path $OutParent ('.backup-' + [Guid]::NewGuid().ToString('N'))
$ExtractTmp = Join-Path $OutParent ('.extract-' + [Guid]::NewGuid().ToString('N'))

try {
    $PackageDir = Join-Path $StageDir $InstallDirName
    $ConfigDir  = Join-Path $StageDir 'packageconfiguration'
    [void][IO.Directory]::CreateDirectory($PackageDir)
    [void][IO.Directory]::CreateDirectory($ConfigDir)

    Copy-Item -LiteralPath $PerlLaunchFull -Destination $PackageDir
    Copy-Item -LiteralPath $ManifestPathFull -Destination (Join-Path $PackageDir 'app.toml')
    Copy-Item -LiteralPath $RunnerExeFull -Destination (Join-Path $PackageDir 'pride-runner.exe')
    Copy-Item -LiteralPath $LicenseFull -Destination (Join-Path $PackageDir 'neurodesk-pride.LICENSE')
    Copy-Item -LiteralPath $NoticeFull -Destination (Join-Path $PackageDir 'NOTICE')
    Copy-Item -LiteralPath $NoticesFull -Destination (Join-Path $PackageDir 'THIRD_PARTY_NOTICES.txt')
    Copy-Item -LiteralPath $XmlFiles[0].FullName -Destination $ConfigDir

    if ($App -eq 'qsmxt') {
        $DownloadsDir = Join-Path $ExtractTmp 'downloads'
        $QsmZip = Get-PinnedDownload $QsmxtZipUrl $QsmxtZipSha256 $CacheDirFull 'qsmxt-v9.22.0-x86_64-pc-windows-msvc.zip' (Join-Path $DownloadsDir 'qsmxt.zip')
        $QsmLic = Get-PinnedDownload $QsmxtLicenseUrl $QsmxtLicenseSha256 $CacheDirFull 'qsmxt-v9.22.0.LICENSE' (Join-Path $DownloadsDir 'qsmxt.LICENSE')
        $QsmExtract = Join-Path $ExtractTmp 'qsmxt'
        [void][IO.Directory]::CreateDirectory($QsmExtract)
        [System.IO.Compression.ZipFile]::ExtractToDirectory($QsmZip, $QsmExtract)
        foreach ($Name in @('qsmxt.exe', 'dcm2niix.exe', 'dcm2niix.LICENSE')) {
            Copy-Item -LiteralPath (Join-Path $QsmExtract $Name) -Destination (Join-Path $PackageDir $Name)
        }
        Copy-Item -LiteralPath $QsmLic -Destination (Join-Path $PackageDir 'qsmxt.LICENSE')
        Copy-Item -LiteralPath (Join-Path $AppDirFull 'pipeline-default.toml') -Destination (Join-Path $PackageDir 'pipeline-default.toml')
    }
    elseif ($WebappBundles.ContainsKey($App)) {
        $Webapp = $WebappBundles[$App]
        $DownloadsDir = Join-Path $ExtractTmp 'downloads'
        $AppZip = Get-PinnedDownload $Webapp.ZipUrl $Webapp.ZipSha256 $CacheDirFull $Webapp.CacheFileName (Join-Path $DownloadsDir "$App.zip")
        $D2nZip = Get-PinnedDownload $Dcm2niixZipUrl $Dcm2niixZipSha256 $CacheDirFull 'dcm2niix_win-v1.0.20261029.zip' (Join-Path $DownloadsDir 'dcm2niix.zip')
        $D2nLic = Get-PinnedDownload $Dcm2niixLicUrl $Dcm2niixLicSha256 $CacheDirFull 'dcm2niix-v1.0.20261029.LICENSE' (Join-Path $DownloadsDir 'dcm2niix.LICENSE')

        $AppExtract = Join-Path $ExtractTmp $App
        $D2nExtract = Join-Path $ExtractTmp 'dcm2niix'
        [void][IO.Directory]::CreateDirectory($AppExtract)
        [void][IO.Directory]::CreateDirectory($D2nExtract)
        [System.IO.Compression.ZipFile]::ExtractToDirectory($AppZip, $AppExtract)
        [System.IO.Compression.ZipFile]::ExtractToDirectory($D2nZip, $D2nExtract)

        $AppDest = Join-Path $PackageDir $Webapp.SubDir
        if ($Webapp.Layout -eq 'single-top-dir') {
            $TopDirs = @(Get-ChildItem -LiteralPath $AppExtract -Directory)
            if ($TopDirs.Count -ne 1) {
                throw "Expected one top-level directory inside $App archive; found $($TopDirs.Count)"
            }
            Copy-Item -LiteralPath $TopDirs[0].FullName -Destination $AppDest -Recurse
        }
        elseif ($Webapp.Layout -eq 'flat') {
            $EntrySrc = Join-Path $AppExtract $Webapp.EntryExe
            if (-not (Test-Path -LiteralPath $EntrySrc -PathType Leaf)) {
                throw "Expected flat archive entry executable '$($Webapp.EntryExe)' not found in $App archive"
            }
            Copy-Item -LiteralPath $AppExtract -Destination $AppDest -Recurse
        }
        else {
            throw "Unsupported webapp archive layout '$($Webapp.Layout)' for $App"
        }

        $StagedEntry = Join-Path $AppDest $Webapp.EntryExe
        if (-not (Test-Path -LiteralPath $StagedEntry -PathType Leaf)) {
            throw "Expected staged entry executable '$($Webapp.EntryExe)' not found under $AppDest"
        }

        Copy-Item -LiteralPath (Join-Path $D2nExtract 'dcm2niix.exe') -Destination (Join-Path $PackageDir 'dcm2niix.exe')
        Copy-Item -LiteralPath $D2nLic -Destination (Join-Path $PackageDir 'dcm2niix.LICENSE')
    }
    elseif ($App -eq 'qiba-msk') {
        $ModelsDir = Join-Path $PackageDir 'models'
        [void][IO.Directory]::CreateDirectory($ModelsDir)
        $StagedModel = Join-Path $ModelsDir 'goyal_sagittal.onnx'
        Copy-Item -LiteralPath $ModelPathFull -Destination $StagedModel
        $ModelHashLower = (Get-FileHash -LiteralPath $StagedModel -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($ModelHashLower -ne $ModelSha256.ToLowerInvariant()) {
            throw "SHA-256 mismatch for ONNX model ${ModelPath}: expected $ModelSha256, got $ModelHashLower"
        }
        # Pin file_sha256 strictly inside the dosma-goyal-sagittal-onnx [[assets]] block.
        $StagedManifestPath = Join-Path $PackageDir 'app.toml'
        $ManifestText = Get-Content -LiteralPath $StagedManifestPath -Raw -Encoding UTF8
        $BlockPattern = '(?ms)(\[\[assets\]\]\s*\r?\n(?:(?!\[\[|\[).*\r?\n)*?id\s*=\s*"dosma-goyal-sagittal-onnx"[^\[]*)'
        $BlockMatch = [regex]::Match($ManifestText, $BlockPattern)
        if (-not $BlockMatch.Success) {
            throw "Could not locate [[assets]] block for id = `"dosma-goyal-sagittal-onnx`" in $StagedManifestPath"
        }
        $Block = $BlockMatch.Groups[1].Value
        if ($Block -match '(?m)^\s*file_sha256\s*=') {
            $UpdatedBlock = [regex]::Replace($Block, '(?m)^\s*file_sha256\s*=\s*"[^"]*"', "file_sha256 = `"$ModelHashLower`"")
        }
        else {
            $UpdatedBlock = $Block.TrimEnd() + "`nfile_sha256 = `"$ModelHashLower`"`n"
        }
        $ManifestText = $ManifestText.Substring(0, $BlockMatch.Index) + $UpdatedBlock + $ManifestText.Substring($BlockMatch.Index + $BlockMatch.Length)
        Set-Content -LiteralPath $StagedManifestPath -Value $ManifestText -NoNewline -Encoding UTF8
        $StagedParityPath = Join-Path $PackageDir 'PARITY-FIXTURE.json'
        Copy-Item -LiteralPath $ParityFixtureFull -Destination $StagedParityPath
        Assert-ValidParityFixture -FixturePath $StagedParityPath -ExpectedModelSha256 $ModelHashLower
    }

    $VcTargetDirs = @()
    $VcOverwriteDirs = New-Object 'System.Collections.Generic.HashSet[string]' ([StringComparer]::Ordinal)
    if ($VcRuntimeDirFull) {
        if ($WebappBundles.ContainsKey($App) -and -not [string]::IsNullOrWhiteSpace($WebappBundles[$App].ExtraVcRelDir)) {
            $ExtraVcDir = Join-Path $PackageDir $WebappBundles[$App].ExtraVcRelDir
            if (-not (Test-Path -LiteralPath $ExtraVcDir -PathType Container)) {
                throw "Expected app-local VC++ runtime target directory not found: $ExtraVcDir"
            }
            # Place VC++ 14.40+ DLLs both next to the native runtime/executable AND next to dcm2niix.exe.
            # Allow overwriting older upstream CRT DLLs only inside $ExtraVcDir (e.g. flames' bundled
            # onnxruntime-node folder), while failing closed on unexpected collisions in $PackageDir.
            [void]$VcOverwriteDirs.Add($ExtraVcDir)
            $VcTargetDirs = @($ExtraVcDir, $PackageDir)
        }
        else {
            $VcTargetDirs = @($PackageDir)
        }

        foreach ($TargetDir in $VcTargetDirs) {
            $AllowOverwrite = $VcOverwriteDirs.Contains($TargetDir)
            foreach ($FileName in $ExpectedVcFiles) {
                $SrcPath = Join-Path $VcRuntimeDirFull $FileName
                $DstPath = Join-Path $TargetDir $FileName
                if (Test-Path -LiteralPath $DstPath) {
                    if (-not $AllowOverwrite) {
                        throw "Unexpected pre-existing VC++ file collision at $DstPath"
                    }
                    $PrevHash = (Get-FileHash -LiteralPath $DstPath -Algorithm SHA256).Hash.ToUpperInvariant()
                    Write-Host "Replacing older upstream VC++ file $DstPath (previous SHA-256: $PrevHash)"
                    Copy-Item -LiteralPath $SrcPath -Destination $DstPath -Force
                }
                else {
                    Copy-Item -LiteralPath $SrcPath -Destination $DstPath
                }
                $StagedItem = Get-Item -LiteralPath $DstPath -Force
                if (($StagedItem.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
                    throw "Staged VC++ runtime file must not be a symbolic link or junction: $DstPath"
                }
                if ([String]::Equals($FileName, $VcNoticeName, [StringComparison]::OrdinalIgnoreCase)) {
                    if ($StagedItem.Length -eq 0) {
                        throw "VC++ redistributable notice file must not be empty: $DstPath"
                    }
                }
                else {
                    Assert-MicrosoftAuthenticode $DstPath
                }
                $StagedHash = (Get-FileHash -LiteralPath $DstPath -Algorithm SHA256).Hash.ToUpperInvariant()
                $ExpectedHash = $PinnedVcHashes[$FileName]
                if ($StagedHash -ne $ExpectedHash) {
                    throw "SHA-256 mismatch for staged VC++ runtime file ${FileName}: expected $ExpectedHash, got $StagedHash"
                }
            }
            $StagedMsvcp = Join-Path $TargetDir 'msvcp140.dll'
            $Info = (Get-Item -LiteralPath $StagedMsvcp).VersionInfo
            $VcVersion = [version]('{0}.{1}.{2}.{3}' -f $Info.FileMajorPart, $Info.FileMinorPart, $Info.FileBuildPart, $Info.FilePrivatePart)
            if ($VcVersion -lt $MinimumVcRuntime) {
                throw "Visual C++ runtime $VcVersion in $VcRuntimeDir is older than required $MinimumVcRuntime"
            }
        }
    }

    # Verify staging root, package dir, and every staged item BEFORE emitting PACKAGE-MANIFEST.txt
    # and executing staged binaries.
    Assert-NoReparsePointInPath $StageDir 'staging directory'
    Assert-NoReparsePointInPath $PackageDir 'staged package directory'
    foreach ($Item in @(Get-ChildItem -LiteralPath $StageDir -Recurse -Force)) {
        if (($Item.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
            throw "Symbolic link or junction refused inside staged bundle before self-check: $($Item.FullName)"
        }
    }

    # Emit PACKAGE-MANIFEST.txt inside $PackageDir so `pride-runner.exe self-check` verifies EVERY
    # deployed file at runtime (including nested SynthSeg DLLs, .node bindings, .onnx weights, and
    # app-local VC++ DLLs) before PRIDE DICOM export.
    $PackageDirResolved = (Resolve-Path -LiteralPath $PackageDir).Path
    $PackageDirWithSep = $PackageDirResolved.TrimEnd('\', '/') + [IO.Path]::DirectorySeparatorChar
    $PackageCommit = (git rev-parse HEAD 2>$null)
    $PackageManifestLines = @(
        "Neurodesk PRIDE package: $App"
        "Commit: $PackageCommit"
        ''
        'SHA-256  path'
    )
    $PackageManifestLines += @(Get-ChildItem -LiteralPath $PackageDirResolved -Recurse -Force) |
        Where-Object { -not $_.PSIsContainer -and -not [String]::Equals($_.Name, 'PACKAGE-MANIFEST.txt', [StringComparison]::OrdinalIgnoreCase) } |
        Sort-Object FullName |
        ForEach-Object {
            $PkgHash = (Get-FileHash -LiteralPath $_.FullName -Algorithm SHA256).Hash.ToUpperInvariant()
            $PkgRel = $_.FullName.Substring($PackageDirWithSep.Length).Replace('\', '/')
            '{0}  {1}' -f $PkgHash, $PkgRel
        }
    Set-Content -LiteralPath (Join-Path $PackageDir 'PACKAGE-MANIFEST.txt') -Value $PackageManifestLines -Encoding UTF8

    # Verify the staged package passes self-check (including PACKAGE-MANIFEST.txt verification)
    # before writing outer BUNDLE-MANIFEST.txt.
    $SelfCheckArgs = @('self-check', '--manifest', (Join-Path $PackageDir 'app.toml'))
    if ($SkipRamCheck) {
        $SelfCheckArgs += '--skip-ram-check'
    }
    & (Join-Path $PackageDir 'pride-runner.exe') @SelfCheckArgs
    if ($LASTEXITCODE -ne 0) { throw "Staged bundle failed self-check" }

    # Re-verify staging root itself (and ancestors) as well as every descendant item.
    Assert-NoReparsePointInPath $StageDir 'staging directory'
    Assert-NoReparsePointInPath $PackageDir 'staged package directory'

    $Commit = (git rev-parse HEAD 2>$null)
    $Root = (Resolve-Path -LiteralPath $StageDir).Path
    $RootWithSep = $Root.TrimEnd('\', '/') + [IO.Path]::DirectorySeparatorChar
    $VcTargetDirsResolved = @($VcTargetDirs | ForEach-Object { (Resolve-Path -LiteralPath $_).Path })

    $AllStagedItems = @(Get-ChildItem -LiteralPath $Root -Recurse -Force)
    foreach ($Item in $AllStagedItems) {
        if (($Item.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
            throw "Symbolic link or junction refused inside staged bundle: $($Item.FullName)"
        }
    }

    $SeenVcByDir = @{}
    foreach ($ResolvedTarget in $VcTargetDirsResolved) {
        $SeenVcByDir[$ResolvedTarget] = New-Object 'System.Collections.Generic.Dictionary[string,string]' ([StringComparer]::OrdinalIgnoreCase)
    }

    $Lines = @(
        "Neurodesk PRIDE bundle: $App"
        "Commit: $Commit"
        ''
        'SHA-256  path'
    )
    $Lines += $AllStagedItems |
        Where-Object { -not $_.PSIsContainer } |
        Sort-Object FullName |
        ForEach-Object {
            $FileHash = (Get-FileHash -LiteralPath $_.FullName -Algorithm SHA256).Hash.ToUpperInvariant()
            if ($VcRuntimeDirFull -and $SeenVcByDir.ContainsKey($_.DirectoryName)) {
                if ($PinnedVcHashes.ContainsKey($_.Name)) {
                    if ([String]::Equals($_.Name, $VcNoticeName, [StringComparison]::OrdinalIgnoreCase) -and $_.Length -eq 0) {
                        throw "Staged VC++ redistributable notice file became empty before publication"
                    }
                    if ($FileHash -ne $PinnedVcHashes[$_.Name]) {
                        throw "Staged VC++ runtime file $($_.Name) changed after verification"
                    }
                    $SeenVcByDir[$_.DirectoryName][$_.Name] = $FileHash
                }
            }
            '{0}  {1}' -f $FileHash, $_.FullName.Substring($RootWithSep.Length)
        }

    if ($VcRuntimeDirFull) {
        foreach ($ResolvedTarget in $VcTargetDirsResolved) {
            foreach ($Name in $ExpectedVcFiles) {
                if (-not $SeenVcByDir[$ResolvedTarget].ContainsKey($Name)) {
                    throw "Pinned VC++ runtime file '$Name' is missing from '$ResolvedTarget' before publication"
                }
            }
        }
    }

    Set-Content -LiteralPath (Join-Path $StageDir 'BUNDLE-MANIFEST.txt') -Value $Lines -Encoding UTF8

    # Publish with atomic no-replace renames so an existing destination is never silently replaced
    # or nested, and any failed rollback still reports the preserved backup path.
    Assert-NoReparsePointInPath $OutDirFull 'output directory'
    $BackedUp = $false
    if ($Force -and (Test-Path -LiteralPath $OutDirFull)) {
        Move-PathNoReplace $OutDirFull $BackupDir
        $BackedUp = $true
    }

    try {
        Move-PathNoReplace $StageDir $OutDirFull
    }
    catch {
        $PublishError = $_
        if ($BackedUp -and (Test-Path -LiteralPath $BackupDir)) {
            if (-not (Test-Path -LiteralPath $OutDirFull)) {
                try {
                    Move-PathNoReplace $BackupDir $OutDirFull
                }
                catch {
                    throw "Failed to publish staged bundle to '$OutDirFull' ($($PublishError.Exception.Message)) and failed to restore previous bundle ($($_.Exception.Message)); previous bundle preserved at '$BackupDir'"
                }
                throw $PublishError
            }
            throw "Failed to publish staged bundle to '$OutDirFull' due to a destination conflict; previous bundle preserved at '$BackupDir': $($PublishError.Exception.Message)"
        }
        throw $PublishError
    }

    if ($BackedUp -and (Test-Path -LiteralPath $BackupDir)) {
        Remove-Item -LiteralPath $BackupDir -Recurse -Force
    }
}
finally {
    if (Test-Path -LiteralPath $StageDir) {
        Remove-Item -LiteralPath $StageDir -Recurse -Force
    }
    if (Test-Path -LiteralPath $ExtractTmp) {
        Remove-Item -LiteralPath $ExtractTmp -Recurse -Force
    }
}

if ($ZipFull) {
    Assert-NoReparsePointInPath $ZipFull 'zip archive'
    $ZipParent = Split-Path -Parent $ZipFull
    if ([string]::IsNullOrEmpty($ZipParent)) { $ZipParent = Resolve-PSProviderPath '.' }
    Assert-NoReparsePointInPath $ZipParent 'zip parent directory'
    [void][IO.Directory]::CreateDirectory($ZipParent)
    $ZipStage = Join-Path $ZipParent ('.zip-stage-' + [Guid]::NewGuid().ToString('N') + '.zip')
    $ZipBackup = Join-Path $ZipParent ('.zip-backup-' + [Guid]::NewGuid().ToString('N') + '.zip')

    try {
        [System.IO.Compression.ZipFile]::CreateFromDirectory(
            $OutDirFull,
            $ZipStage,
            [System.IO.Compression.CompressionLevel]::Optimal,
            $false
        )
        Assert-NoReparsePointInPath $ZipFull 'zip archive'
        $ZipBackedUp = $false
        if ($Force -and (Test-Path -LiteralPath $ZipFull)) {
            if (Test-Path -LiteralPath $ZipFull -PathType Container) {
                throw "Zip archive destination '$Zip' is an existing directory"
            }
            Move-PathNoReplace $ZipFull $ZipBackup
            $ZipBackedUp = $true
        }
        try {
            Move-PathNoReplace $ZipStage $ZipFull
        }
        catch {
            $ZipPublishError = $_
            if ($ZipBackedUp -and (Test-Path -LiteralPath $ZipBackup)) {
                if (-not (Test-Path -LiteralPath $ZipFull)) {
                    try {
                        Move-PathNoReplace $ZipBackup $ZipFull
                    }
                    catch {
                        throw "Failed to publish ZIP archive to '$ZipFull' ($($ZipPublishError.Exception.Message)) and failed to restore previous archive ($($_.Exception.Message)); previous archive preserved at '$ZipBackup'"
                    }
                    throw $ZipPublishError
                }
                throw "Failed to publish ZIP archive to '$ZipFull' due to a destination conflict; previous archive preserved at '$ZipBackup': $($ZipPublishError.Exception.Message)"
            }
            throw $ZipPublishError
        }
        if ($ZipBackedUp -and (Test-Path -LiteralPath $ZipBackup)) {
            Remove-Item -LiteralPath $ZipBackup -Force
        }
    }
    finally {
        if (Test-Path -LiteralPath $ZipStage) {
            Remove-Item -LiteralPath $ZipStage -Force
        }
    }
}
Write-Host "Bundle written to $OutDir"
