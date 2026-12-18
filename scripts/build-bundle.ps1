param(
    [Parameter(Mandatory = $true)]
    [ValidatePattern('^[a-z0-9-]+$')]
    [string]$App,
    [string]$OutDir = "dist\neurodesk-pride-$App",
    [string]$RunnerExe = "target\release\pride-runner.exe",
    [string]$ManifestPath,
    [string]$VcRuntimeDir,
    [string]$VcRuntimeChecksums,
    [string]$ModelPath,
    [string]$ModelSha256,
    [string]$ModelLicense,
    [string]$ParityFixture,
    [string]$DownloadCacheDir,
    [string]$Zip,
    [switch]$ShowPins,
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
        return
    }
    $IsDir = Test-Path -LiteralPath $Source -PathType Container
    for ($Attempt = 1; $Attempt -le 6; $Attempt++) {
        try {
            if ($IsDir) {
                [IO.Directory]::Move($Source, $Destination)
            }
            else {
                [IO.File]::Move($Source, $Destination)
            }
            return
        }
        catch {
            # Retry only on transient Windows sharing/AV scan locks when destination does not exist.
            if ($Attempt -eq 6 -or (Test-Path -LiteralPath $Destination)) {
                throw
            }
            Write-Warning "Transient move failure '$Source' -> '$Destination' (attempt $Attempt/6): $($_.Exception.Message)"
            Start-Sleep -Seconds ($Attempt * 2)
        }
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
    foreach ($Required in @('schema_version', 'model_sha256', 'status', 'rust_tract_onnx_verified', 'replay_metrics_present', 'spatial_alignment_verified', 'min_cartilage_dice')) {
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
    foreach ($BoolField in @('rust_tract_onnx_verified', 'replay_metrics_present', 'spatial_alignment_verified')) {
        $BoolVal = $Doc.$BoolField
        if ($BoolVal -isnot [bool] -or -not $BoolVal) {
            throw "DOSMA parity fixture '$FixturePath' must record literal boolean $BoolField = true"
        }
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

# External license SHA-256 pins keyed strictly by upstream GitHub release tag for archives
# whose upstream Windows ZIP does not ship a standalone LICENSE file. All upstream release
# archive URLs, archive SHA-256s, and archive layouts live exclusively in apps/<app>/app.toml.
$QsmxtLicensePins = @{
    'v9.22.0' = '3972DC9744F6499F0F9B2DBF76696F2AE7AD8AF9B23DDE66D6AF86C9DFB36986'
}
$Dcm2niixLicensePins = @{
    'v1.0.20261029' = 'BB1452A7FB8F9CD740C4E589DA43F2853490E7D251CED3CFE985E535B7EC39FC'
}

function Get-ManifestAsset([object]$ManifestObj, [string]$AssetId, [string]$Context) {
    $Matched = @($ManifestObj.assets | Where-Object { $_.id -eq $AssetId })
    if ($Matched.Count -ne 1) {
        throw "Expected exactly one [[assets]] entry with id='$AssetId' for ${Context}; found $($Matched.Count)"
    }
    return $Matched[0]
}

function Assert-PinnedRemoteAsset([object]$Asset, [string]$Context) {
    if ([string]::IsNullOrWhiteSpace($Asset.source_url)) {
        throw "Asset '$($Asset.id)' for $Context is missing required source_url in app.toml"
    }
    if ([string]::IsNullOrWhiteSpace($Asset.archive_sha256) -or $Asset.archive_sha256 -notmatch '^[0-9A-Fa-f]{64}$') {
        throw "Asset '$($Asset.id)' for $Context is missing valid 64-hex archive_sha256 in app.toml"
    }
}

function Get-GitHubReleaseTag([string]$Url, [string]$ExpectedOwnerRepo) {
    try {
        $Uri = [Uri]$Url
    }
    catch {
        throw "Invalid asset source_url '$Url': $($_.Exception.Message)"
    }
    if ($Uri.Scheme -ne 'https' -or -not [String]::Equals($Uri.Host, 'github.com', [StringComparison]::OrdinalIgnoreCase)) {
        throw "Expected https://github.com release URL for ${ExpectedOwnerRepo}, got '$Url'"
    }
    $Segments = @($Uri.AbsolutePath.Trim('/').Split('/'))
    if ($Segments.Count -ne 6 `
        -or -not [String]::Equals("$($Segments[0])/$($Segments[1])", $ExpectedOwnerRepo, [StringComparison]::OrdinalIgnoreCase) `
        -or $Segments[2] -ne 'releases' `
        -or $Segments[3] -ne 'download' `
        -or [string]::IsNullOrWhiteSpace($Segments[4]) `
        -or [string]::IsNullOrWhiteSpace($Segments[5])) {
        throw "Release URL '$Url' does not match expected GitHub release asset shape for $ExpectedOwnerRepo"
    }
    $Tag = $Segments[4]
    if ($Tag -notmatch '^[A-Za-z0-9._-]+$') {
        throw "Unexpected characters in parsed release tag '$Tag' from '$Url'"
    }
    return $Tag
}

function Get-SafeCacheFileName([string]$Url, [string]$Sha256) {
    try {
        $Uri = [Uri]$Url
    }
    catch {
        throw "Invalid URL '$Url' when deriving download cache file name"
    }
    $Segments = @($Uri.AbsolutePath.Trim('/').Split('/'))
    if ($Segments.Count -eq 0) {
        throw "Cannot derive cache file name from URL '$Url'"
    }
    $Base = $Segments[$Segments.Count - 1]
    if ([string]::IsNullOrWhiteSpace($Base) -or $Base -eq '.' -or $Base -eq '..' -or $Base -notmatch '^[A-Za-z0-9._-]+$') {
        throw "Unsafe archive file name '$Base' derived from URL '$Url'"
    }
    $Prefix = $Sha256.ToLowerInvariant().Substring(0, 12)
    return "$Prefix-$Base"
}

function Resolve-BundlePins([string]$AppId, [object]$ManifestObj) {
    $Pkg = $ManifestObj.packaging
    $ExtraVcRel = if ($null -ne $Pkg -and -not [string]::IsNullOrWhiteSpace($Pkg.vc_extra_rel_dir)) {
        $Pkg.vc_extra_rel_dir.Replace('/', [IO.Path]::DirectorySeparatorChar)
    } else { $null }
    $RequiresVc = if ($null -ne $Pkg) { [bool]$Pkg.requires_vc_runtime } else { $false }
    $DisallowNative = if ($null -ne $Pkg) { [bool]$Pkg.disallow_native_libs } else { $false }

    if ($AppId -eq 'qsmxt') {
        $QsmAsset = Get-ManifestAsset $ManifestObj 'qsmxt' 'qsmxt'
        $D2nAsset = Get-ManifestAsset $ManifestObj 'dcm2niix' 'qsmxt'
        Assert-PinnedRemoteAsset $QsmAsset 'qsmxt'
        Assert-PinnedRemoteAsset $D2nAsset 'qsmxt'
        if ($QsmAsset.source_url -ne $D2nAsset.source_url `
            -or -not [String]::Equals($QsmAsset.archive_sha256, $D2nAsset.archive_sha256, [StringComparison]::OrdinalIgnoreCase)) {
            throw "qsmxt manifest assets 'qsmxt' and 'dcm2niix' must share identical source_url and archive_sha256"
        }
        $QsmTag = Get-GitHubReleaseTag $QsmAsset.source_url 'QSMxT/QSMxT'
        if (-not $QsmxtLicensePins.ContainsKey($QsmTag)) {
            throw "No pinned QSMxT LICENSE SHA-256 registered for release tag '$QsmTag' in build-bundle.ps1"
        }
        $QsmLicUrl = "https://raw.githubusercontent.com/QSMxT/QSMxT/$QsmTag/LICENSE"
        $QsmLicSha = $QsmxtLicensePins[$QsmTag].ToUpperInvariant()
        return [ordered]@{
            app                  = $AppId
            install_dir          = $ManifestObj.pride.install_dir
            is_webapp            = $false
            requires_vc_runtime  = $RequiresVc
            disallow_native_libs = $DisallowNative
            extra_vc_rel_dir     = $ExtraVcRel
            qsmxt_zip_url        = $QsmAsset.source_url
            qsmxt_zip_sha256     = $QsmAsset.archive_sha256.ToUpperInvariant()
            qsmxt_cache_name     = Get-SafeCacheFileName $QsmAsset.source_url $QsmAsset.archive_sha256
            qsmxt_tag            = $QsmTag
            qsmxt_license_url    = $QsmLicUrl
            qsmxt_license_sha256 = $QsmLicSha
            qsmxt_license_cache  = Get-SafeCacheFileName $QsmLicUrl $QsmLicSha
        }
    }
    elseif ($null -ne $ManifestObj.webapp) {
        $CliAsset = Get-ManifestAsset $ManifestObj $ManifestObj.webapp.cli_asset_id $AppId
        $D2nAsset = Get-ManifestAsset $ManifestObj $ManifestObj.webapp.dcm2niix_asset_id $AppId
        Assert-PinnedRemoteAsset $CliAsset $AppId
        Assert-PinnedRemoteAsset $D2nAsset $AppId

        $RelSegments = @($CliAsset.relative_path -split '/')
        if ($RelSegments.Count -ne 2 -or [string]::IsNullOrWhiteSpace($RelSegments[0]) -or [string]::IsNullOrWhiteSpace($RelSegments[1])) {
            throw "Expected webapp CLI relative_path '<subdir>/<exe>' for '$AppId', got '$($CliAsset.relative_path)'"
        }
        $Layout = $ManifestObj.webapp.archive_layout
        if ($Layout -ne 'single-top-dir' -and $Layout -ne 'flat') {
            throw "Unsupported webapp.archive_layout '$Layout' for '$AppId'"
        }
        $D2nTag = Get-GitHubReleaseTag $D2nAsset.source_url 'rordenlab/dcm2niix'
        if (-not $Dcm2niixLicensePins.ContainsKey($D2nTag)) {
            throw "No pinned dcm2niix license.txt SHA-256 registered for release tag '$D2nTag' in build-bundle.ps1"
        }
        $D2nLicUrl = "https://raw.githubusercontent.com/rordenlab/dcm2niix/$D2nTag/license.txt"
        $D2nLicSha = $Dcm2niixLicensePins[$D2nTag].ToUpperInvariant()
        return [ordered]@{
            app                     = $AppId
            install_dir             = $ManifestObj.pride.install_dir
            is_webapp               = $true
            layout                  = $Layout
            sub_dir                 = $RelSegments[0]
            entry_exe               = $RelSegments[1]
            app_zip_url             = $CliAsset.source_url
            app_zip_sha256          = $CliAsset.archive_sha256.ToUpperInvariant()
            app_cache_name          = Get-SafeCacheFileName $CliAsset.source_url $CliAsset.archive_sha256
            dcm2niix_zip_url        = $D2nAsset.source_url
            dcm2niix_zip_sha256     = $D2nAsset.archive_sha256.ToUpperInvariant()
            dcm2niix_cache_name     = Get-SafeCacheFileName $D2nAsset.source_url $D2nAsset.archive_sha256
            dcm2niix_tag            = $D2nTag
            dcm2niix_license_url    = $D2nLicUrl
            dcm2niix_license_sha256 = $D2nLicSha
            dcm2niix_license_cache  = Get-SafeCacheFileName $D2nLicUrl $D2nLicSha
            requires_vc_runtime     = $RequiresVc
            disallow_native_libs    = $DisallowNative
            extra_vc_rel_dir        = $ExtraVcRel
        }
    }
    elseif ($AppId -eq 'qiba-msk') {
        $ModelAsset = Get-ManifestAsset $ManifestObj 'dosma-goyal-sagittal-onnx' 'qiba-msk'
        $Pins = [ordered]@{
            app                  = $AppId
            install_dir          = $ManifestObj.pride.install_dir
            is_webapp            = $false
            requires_vc_runtime  = $RequiresVc
            disallow_native_libs = $DisallowNative
            extra_vc_rel_dir     = $ExtraVcRel
        }
        if (-not [string]::IsNullOrWhiteSpace($ModelAsset.source_url) `
            -or -not [string]::IsNullOrWhiteSpace($ModelAsset.archive_sha256)) {
            Assert-PinnedRemoteAsset $ModelAsset 'qiba-msk'
            if ([string]::IsNullOrWhiteSpace($ModelAsset.file_sha256) `
                -or -not [String]::Equals($ModelAsset.archive_sha256, $ModelAsset.file_sha256, [StringComparison]::OrdinalIgnoreCase)) {
                throw "qiba-msk manifest asset 'dosma-goyal-sagittal-onnx' must pin matching file_sha256 and archive_sha256 when source_url is set"
            }
            $Pins['model_url'] = $ModelAsset.source_url
            $Pins['model_sha256'] = $ModelAsset.file_sha256.ToUpperInvariant()
            $Pins['model_cache_name'] = Get-SafeCacheFileName $ModelAsset.source_url $ModelAsset.file_sha256
        }
        return $Pins
    }
    return [ordered]@{
        app                  = $AppId
        install_dir          = $ManifestObj.pride.install_dir
        is_webapp            = $false
        requires_vc_runtime  = $RequiresVc
        disallow_native_libs = $DisallowNative
        extra_vc_rel_dir     = $ExtraVcRel
    }
}

# Resolve every path once against PowerShell's current filesystem location (never process CWD).
$OutDirFull = Resolve-PSProviderPath $OutDir
$RunnerExeFull = Resolve-PSProviderPath $RunnerExe
$AppDirFull = Resolve-PSProviderPath (Join-Path 'apps' $App)
$ManifestPathFull = if ($ManifestPath) { Resolve-PSProviderPath $ManifestPath } else { Join-Path $AppDirFull 'app.toml' }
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

$ManifestJsonRaw = (& $RunnerExeFull validate-manifest --manifest $ManifestPathFull --json | Out-String)
if ($LASTEXITCODE -ne 0) { throw "Manifest validation failed for $ManifestPathFull" }
$ManifestObj = $ManifestJsonRaw | ConvertFrom-Json
if ($ManifestObj.id -ne $App) {
    throw "Manifest id '$($ManifestObj.id)' in $ManifestPathFull does not match -App '$App'"
}
$ResolvedPins = Resolve-BundlePins -AppId $App -ManifestObj $ManifestObj
if ($ShowPins) {
    $ResolvedPins | ConvertTo-Json -Depth 4
    return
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
        if (-not $ResolvedPins.Contains('model_url') -or -not $ResolvedPins.Contains('model_sha256')) {
            throw "-App qiba-msk requires -ModelPath pointing to the exported models/goyal_sagittal.onnx file (or pinned source_url/file_sha256 in apps/qiba-msk/app.toml)"
        }
        $PinnedModelSha = [string]$ResolvedPins['model_sha256']
        if ([string]::IsNullOrWhiteSpace($ModelSha256)) {
            $ModelSha256 = $PinnedModelSha.ToLowerInvariant()
        }
        elseif (-not [String]::Equals($ModelSha256, $PinnedModelSha, [StringComparison]::OrdinalIgnoreCase)) {
            throw "-ModelSha256 '$ModelSha256' does not match pinned dosma-goyal-sagittal-onnx file_sha256 '$PinnedModelSha' in $ManifestPathFull"
        }
        if ([string]::IsNullOrWhiteSpace($ModelLicense)) {
            $ModelLicense = Join-Path $AppDirFull 'DOSMA.LICENSE'
        }
        if ([string]::IsNullOrWhiteSpace($ParityFixture)) {
            $ParityFixture = Join-Path $AppDirFull 'PARITY-FIXTURE.json'
        }
    }
    else {
        Assert-NoReparsePointInPath $ModelPathFull 'ONNX model'
        if (-not (Test-Path -LiteralPath $ModelPathFull -PathType Leaf)) {
            throw "ONNX model not found: $ModelPath"
        }
        if ([string]::IsNullOrWhiteSpace($ModelSha256) -or $ModelSha256 -notmatch '^[0-9A-Fa-f]{64}$') {
            throw "-App qiba-msk requires explicit -ModelSha256 (64 hex characters) to pin models/goyal_sagittal.onnx"
        }
        if ([string]::IsNullOrWhiteSpace($ModelLicense)) {
            throw "-App qiba-msk requires -ModelLicense pointing to the non-empty upstream DOSMA GPL-3.0 license file staged to models/DOSMA.LICENSE"
        }
    }
    $ModelLicenseFull = Resolve-PSProviderPath $ModelLicense
    Assert-NoReparsePointInPath $ModelLicenseFull 'DOSMA model license'
    if (-not (Test-Path -LiteralPath $ModelLicenseFull -PathType Leaf)) {
        throw "DOSMA model license file not found: $ModelLicense"
    }
    if ((Get-Item -LiteralPath $ModelLicenseFull).Length -le 0) {
        throw "DOSMA model license file must not be empty: $ModelLicense"
    }
    $ModelLicenseLines = @((Get-Content -LiteralPath $ModelLicenseFull -Raw -Encoding UTF8) -split "`r?`n")
    $HasGplHeader = $false
    $HasGplV3Line = $false
    $HasOtherGplHeader = $false
    foreach ($RawLicLine in $ModelLicenseLines) {
        $TrimmedLicLine = $RawLicLine.Trim([char]' ', [char]"`t")
        if ([String]::Equals($TrimmedLicLine, 'GNU GENERAL PUBLIC LICENSE', [StringComparison]::Ordinal)) {
            $HasGplHeader = $true
        }
        elseif ([String]::Equals($TrimmedLicLine, 'Version 3, 29 June 2007', [StringComparison]::Ordinal)) {
            $HasGplV3Line = $true
        }
        elseif ([String]::Equals($TrimmedLicLine, 'GNU LESSER GENERAL PUBLIC LICENSE', [StringComparison]::OrdinalIgnoreCase) `
            -or [String]::Equals($TrimmedLicLine, 'GNU AFFERO GENERAL PUBLIC LICENSE', [StringComparison]::OrdinalIgnoreCase)) {
            $HasOtherGplHeader = $true
        }
    }
    if (-not ($HasGplHeader -and $HasGplV3Line) -or $HasOtherGplHeader) {
        throw "DOSMA model license file '$ModelLicense' must contain the GNU General Public License Version 3 text (exact lines 'GNU GENERAL PUBLIC LICENSE' and 'Version 3, 29 June 2007')"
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

$AppRequiresVcRuntime = [bool]$ResolvedPins.requires_vc_runtime
$AppIsZeroDllWasm = [bool]$ResolvedPins.disallow_native_libs
if ($AppRequiresVcRuntime -and [string]::IsNullOrWhiteSpace($VcRuntimeDirFull)) {
    throw "-App $App requires pinned Visual C++ 14.40+ runtime DLLs: pass -VcRuntimeDir and -VcRuntimeChecksums (stage via ./scripts/export-vc-runtime.ps1 -FromPinnedRedist)"
}
if ($AppIsZeroDllWasm -and -not [string]::IsNullOrWhiteSpace($VcRuntimeDirFull)) {
    throw "-App $App is a zero-DLL bundle (packaging.disallow_native_libs = true) and must not be built with -VcRuntimeDir"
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

& $RunnerExeFull check-xml --manifest $ManifestPathFull --xml $XmlFiles[0].FullName
if ($LASTEXITCODE -ne 0) { throw "PRIDE XML is out of sync with $ManifestPathFull" }

$InstallDirName = $ResolvedPins.install_dir

# Build and verify everything inside a private staging directory before touching $OutDirFull.
$OutParent = Split-Path -Parent $OutDirFull
if ([string]::IsNullOrEmpty($OutParent)) { $OutParent = Resolve-PSProviderPath '.' }
Assert-NoReparsePointInPath $OutParent 'output parent directory'
Assert-NoReparsePointInPath $OutDirFull 'output directory'
[void][IO.Directory]::CreateDirectory($OutParent)
function Remove-DirWithRetry([string]$Path) {
    for ($Attempt = 1; $Attempt -le 6; $Attempt++) {
        if (-not (Test-Path -LiteralPath $Path)) { return }
        try {
            Remove-Item -LiteralPath $Path -Recurse -Force -ErrorAction Stop
            return
        }
        catch {
            if ($Attempt -eq 6) {
                if (-not $RunningOnLinux) {
                    & cmd /c rd /s /q "$Path"
                    if (-not (Test-Path -LiteralPath $Path)) { return }
                }
                throw
            }
            Write-Warning "Transient directory removal failure for '$Path' (attempt $Attempt/6): $($_.Exception.Message)"
            Start-Sleep -Seconds ($Attempt * 2)
        }
    }
}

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
        $QsmZip = Get-PinnedDownload $ResolvedPins.qsmxt_zip_url $ResolvedPins.qsmxt_zip_sha256 $CacheDirFull $ResolvedPins.qsmxt_cache_name (Join-Path $DownloadsDir 'qsmxt.zip')
        $QsmLic = Get-PinnedDownload $ResolvedPins.qsmxt_license_url $ResolvedPins.qsmxt_license_sha256 $CacheDirFull $ResolvedPins.qsmxt_license_cache (Join-Path $DownloadsDir 'qsmxt.LICENSE')
        $QsmExtract = Join-Path $ExtractTmp 'qsmxt'
        [void][IO.Directory]::CreateDirectory($QsmExtract)
        [System.IO.Compression.ZipFile]::ExtractToDirectory($QsmZip, $QsmExtract)
        foreach ($Name in @('qsmxt.exe', 'dcm2niix.exe', 'dcm2niix.LICENSE')) {
            Copy-Item -LiteralPath (Join-Path $QsmExtract $Name) -Destination (Join-Path $PackageDir $Name)
        }
        Copy-Item -LiteralPath $QsmLic -Destination (Join-Path $PackageDir 'qsmxt.LICENSE')
        Copy-Item -LiteralPath (Join-Path $AppDirFull 'pipeline-default.toml') -Destination (Join-Path $PackageDir 'pipeline-default.toml')
    }
    elseif ($ResolvedPins.is_webapp) {
        $DownloadsDir = Join-Path $ExtractTmp 'downloads'
        $AppZip = Get-PinnedDownload $ResolvedPins.app_zip_url $ResolvedPins.app_zip_sha256 $CacheDirFull $ResolvedPins.app_cache_name (Join-Path $DownloadsDir "$App.zip")
        $D2nZip = Get-PinnedDownload $ResolvedPins.dcm2niix_zip_url $ResolvedPins.dcm2niix_zip_sha256 $CacheDirFull $ResolvedPins.dcm2niix_cache_name (Join-Path $DownloadsDir 'dcm2niix.zip')
        $D2nLic = Get-PinnedDownload $ResolvedPins.dcm2niix_license_url $ResolvedPins.dcm2niix_license_sha256 $CacheDirFull $ResolvedPins.dcm2niix_license_cache (Join-Path $DownloadsDir 'dcm2niix.LICENSE')

        $AppExtract = Join-Path $ExtractTmp $App
        $D2nExtract = Join-Path $ExtractTmp 'dcm2niix'
        [void][IO.Directory]::CreateDirectory($AppExtract)
        [void][IO.Directory]::CreateDirectory($D2nExtract)
        [System.IO.Compression.ZipFile]::ExtractToDirectory($AppZip, $AppExtract)
        [System.IO.Compression.ZipFile]::ExtractToDirectory($D2nZip, $D2nExtract)

        $AppDest = Join-Path $PackageDir $ResolvedPins.sub_dir
        if ($ResolvedPins.layout -eq 'single-top-dir') {
            $TopItems = @(Get-ChildItem -LiteralPath $AppExtract -Force)
            if ($TopItems.Count -ne 1 -or -not $TopItems[0].PSIsContainer) {
                throw "Expected exactly one top-level directory (and no stray top-level files) inside $App archive; found $($TopItems.Count) top-level item(s)"
            }
            Copy-Item -LiteralPath $TopItems[0].FullName -Destination $AppDest -Recurse
        }
        elseif ($ResolvedPins.layout -eq 'flat') {
            $EntrySrc = Join-Path $AppExtract $ResolvedPins.entry_exe
            if (-not (Test-Path -LiteralPath $EntrySrc -PathType Leaf)) {
                throw "Expected flat archive entry executable '$($ResolvedPins.entry_exe)' not found in $App archive"
            }
            Copy-Item -LiteralPath $AppExtract -Destination $AppDest -Recurse
        }
        else {
            throw "Unsupported webapp archive layout '$($ResolvedPins.layout)' for $App"
        }

        $StagedEntry = Join-Path $AppDest $ResolvedPins.entry_exe
        if (-not (Test-Path -LiteralPath $StagedEntry -PathType Leaf)) {
            throw "Expected staged entry executable '$($ResolvedPins.entry_exe)' not found under $AppDest"
        }

        Copy-Item -LiteralPath (Join-Path $D2nExtract 'dcm2niix.exe') -Destination (Join-Path $PackageDir 'dcm2niix.exe')
        Copy-Item -LiteralPath $D2nLic -Destination (Join-Path $PackageDir 'dcm2niix.LICENSE')
    }
    elseif ($App -eq 'qiba-msk') {
        $ModelsDir = Join-Path $PackageDir 'models'
        [void][IO.Directory]::CreateDirectory($ModelsDir)
        $StagedModel = Join-Path $ModelsDir 'goyal_sagittal.onnx'
        if ([string]::IsNullOrWhiteSpace($ModelPathFull)) {
            $null = Get-PinnedDownload $ResolvedPins['model_url'] $ResolvedPins['model_sha256'] $CacheDirFull $ResolvedPins['model_cache_name'] $StagedModel
        }
        else {
            Copy-Item -LiteralPath $ModelPathFull -Destination $StagedModel
        }
        $StagedLicense = Join-Path $ModelsDir 'DOSMA.LICENSE'
        Copy-Item -LiteralPath $ModelLicenseFull -Destination $StagedLicense
        $ModelHashLower = (Get-FileHash -LiteralPath $StagedModel -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($ModelHashLower -ne $ModelSha256.ToLowerInvariant()) {
            throw "SHA-256 mismatch for ONNX model: expected $ModelSha256, got $ModelHashLower"
        }
        # Pin file_sha256 strictly inside the dosma-goyal-sagittal-onnx [[assets]] entry using
        # pride-runner's TOML 1.0 format-preserving editor (`pin-asset`), preserving byte-for-byte
        # identity when the staged pin already matches (case-insensitively) and stripping stale
        # upstream source_url / archive_sha256 only when a local -ModelPath replaces the model.
        $StagedManifestPath = Join-Path $PackageDir 'app.toml'
        $StagedAssetBefore = Get-ManifestAsset $ManifestObj 'dosma-goyal-sagittal-onnx' 'qiba-msk'
        $MatchesExistingPin = (-not [string]::IsNullOrWhiteSpace($StagedAssetBefore.file_sha256)) `
            -and [String]::Equals([string]$StagedAssetBefore.file_sha256, $ModelHashLower, [StringComparison]::OrdinalIgnoreCase)
        if (-not $MatchesExistingPin) {
            $PinArgs = @(
                'pin-asset',
                '--manifest', $StagedManifestPath,
                '--asset-id', 'dosma-goyal-sagittal-onnx',
                '--file-sha256', $ModelHashLower
            )
            if (-not [string]::IsNullOrWhiteSpace($ModelPathFull)) {
                $PinArgs += '--clear-remote-provenance'
            }
            & $RunnerExeFull @PinArgs
            if ($LASTEXITCODE -ne 0) {
                throw "Failed to pin dosma-goyal-sagittal-onnx in staged manifest: $StagedManifestPath"
            }
        }
        # Parser-verify the staged manifest via pride-runner so no edge case can leave a
        # mismatched file_sha256 or stale upstream source_url/archive_sha256 on a local override.
        $StagedManifestJsonRaw = (& $RunnerExeFull validate-manifest --manifest $StagedManifestPath --json | Out-String)
        if ($LASTEXITCODE -ne 0) {
            throw "Staged qiba-msk manifest failed validation after pinning: $StagedManifestPath"
        }
        $StagedAssetAfter = Get-ManifestAsset ($StagedManifestJsonRaw | ConvertFrom-Json) 'dosma-goyal-sagittal-onnx' 'qiba-msk'
        if (-not [String]::Equals([string]$StagedAssetAfter.file_sha256, $ModelHashLower, [StringComparison]::OrdinalIgnoreCase)) {
            throw "Staged qiba-msk file_sha256 '$($StagedAssetAfter.file_sha256)' does not match expected '$ModelHashLower'"
        }
        if (-not $MatchesExistingPin -and -not [string]::IsNullOrWhiteSpace($ModelPathFull)) {
            if (-not [string]::IsNullOrWhiteSpace($StagedAssetAfter.source_url) -or -not [string]::IsNullOrWhiteSpace($StagedAssetAfter.archive_sha256)) {
                throw "Local -ModelPath override left stale upstream source_url/archive_sha256 in staged $StagedManifestPath"
            }
        }
        $StagedParityPath = Join-Path $PackageDir 'PARITY-FIXTURE.json'
        Copy-Item -LiteralPath $ParityFixtureFull -Destination $StagedParityPath
        Assert-ValidParityFixture -FixturePath $StagedParityPath -ExpectedModelSha256 $ModelHashLower
    }

    $VcTargetDirs = @()
    $VcVerifyOnlyDirs = @()
    if ($VcRuntimeDirFull) {
        if (-not [string]::IsNullOrWhiteSpace($ResolvedPins.extra_vc_rel_dir)) {
            $ExtraVcDir = Join-Path $PackageDir $ResolvedPins.extra_vc_rel_dir
            if (-not (Test-Path -LiteralPath $ExtraVcDir -PathType Container)) {
                throw "Expected app-local VC++ runtime target directory not found: $ExtraVcDir"
            }
            # Preserve upstream neurodesk/webapps portable archive trees byte-for-byte whenever the
            # archive already ships manifest.json and app-local VC++ 14.40+ DLLs in $ExtraVcDir.
            # Overwriting upstream DLLs would invalidate the archive's own manifest.json.
            $UpstreamRoot = if ($ResolvedPins.is_webapp -and -not [string]::IsNullOrWhiteSpace($ResolvedPins.sub_dir)) {
                Join-Path $PackageDir $ResolvedPins.sub_dir
            } else { $null }
            $HasUpstreamManifest = (-not [string]::IsNullOrWhiteSpace($UpstreamRoot)) `
                -and (Test-Path -LiteralPath (Join-Path $UpstreamRoot 'manifest.json') -PathType Leaf)
            $HasUpstreamVc = (Test-Path -LiteralPath (Join-Path $ExtraVcDir 'msvcp140.dll') -PathType Leaf) `
                -and (Test-Path -LiteralPath (Join-Path $ExtraVcDir 'vcruntime140.dll') -PathType Leaf)
            if ($HasUpstreamManifest -and $HasUpstreamVc) {
                Write-Host "Preserving upstream webapps VC++ runtime intact in $ExtraVcDir (covered by upstream manifest.json)"
                $VcVerifyOnlyDirs = @($ExtraVcDir)
                $VcTargetDirs = @($PackageDir)
            }
            else {
                # Upstream archive (e.g. flat Rust zip without bundled CRT) lacks app-local VC++ DLLs:
                # stage VC++ 14.40+ DLLs next to both the native executable and wrapper-owned dcm2niix.exe.
                $VcTargetDirs = @($ExtraVcDir, $PackageDir)
            }
        }
        else {
            $VcTargetDirs = @($PackageDir)
        }

        foreach ($VerifyDir in $VcVerifyOnlyDirs) {
            foreach ($FileName in $ExpectedVcFiles) {
                if ([String]::Equals($FileName, $VcNoticeName, [StringComparison]::OrdinalIgnoreCase)) { continue }
                $ExistingPath = Join-Path $VerifyDir $FileName
                if (-not (Test-Path -LiteralPath $ExistingPath -PathType Leaf)) { continue }
                $ExistingItem = Get-Item -LiteralPath $ExistingPath -Force
                if (($ExistingItem.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
                    throw "Upstream VC++ runtime file must not be a symbolic link or junction: $ExistingPath"
                }
                Assert-MicrosoftAuthenticode $ExistingPath
            }
            $UpstreamMsvcp = Join-Path $VerifyDir 'msvcp140.dll'
            $Info = (Get-Item -LiteralPath $UpstreamMsvcp).VersionInfo
            $VcVersion = [version]('{0}.{1}.{2}.{3}' -f $Info.FileMajorPart, $Info.FileMinorPart, $Info.FileBuildPart, $Info.FilePrivatePart)
            if ($VcVersion -lt $MinimumVcRuntime) {
                throw "Upstream Visual C++ runtime $VcVersion in $VerifyDir is older than required $MinimumVcRuntime"
            }
        }

        foreach ($TargetDir in $VcTargetDirs) {
            foreach ($FileName in $ExpectedVcFiles) {
                $SrcPath = Join-Path $VcRuntimeDirFull $FileName
                $DstPath = Join-Path $TargetDir $FileName
                if (Test-Path -LiteralPath $DstPath) {
                    throw "Unexpected pre-existing VC++ file collision at $DstPath"
                }
                Copy-Item -LiteralPath $SrcPath -Destination $DstPath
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
        Remove-DirWithRetry $BackupDir
    }
}
finally {
    if (Test-Path -LiteralPath $StageDir) {
        Remove-DirWithRetry $StageDir
    }
    if (Test-Path -LiteralPath $ExtractTmp) {
        Remove-DirWithRetry $ExtractTmp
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
