<#
.SYNOPSIS
    Packages Zing for Microsoft Store / Windows MSIX distribution (.msix).
.DESCRIPTION
    1. Builds @zing/desktop frontend and @zing/extension (Chrome MV3 + Firefox WebExtension) unless -SkipFrontendBuild.
    2. Compiles release binaries (zing-desktop.exe, zing.exe, idmctl.exe, zing-nmh.exe) unless -SkipRustBuild.
    3. Stages binaries, bundled media tools, extension assets, and Store-compliant PNG visual assets.
    4. Generates AppxManifest.xml (matching Partner Center identity) and resources.pri via Windows SDK makepri.exe.
    5. Packs dist/Zing_<version>_x64.msix via Windows SDK makeappx.exe and updates dist/SHA256SUMS.txt.
       (Optional -SignDevCert creates/uses a local self-signed certificate matching -Publisher for sideload testing;
        Microsoft Store Partner Center accepts unsigned .msix packages and signs them during certification.)
#>
[CmdletBinding()]
param(
    [string]$IdentityName = "dxniyvl.ZingDownloadManager",
    [string]$Publisher = "CN=5A8298CA-F898-49F3-9042-C3B5D221C597",
    [string]$PublisherDisplayName = "dxniyvl",
    [string]$DisplayName = "Zing Download Manager",
    [switch]$SkipFrontendBuild,
    [switch]$SkipRustBuild,
    [switch]$SignDevCert,
    [switch]$AllowOlderSignedXpi
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$Root = Resolve-Path (Join-Path $PSScriptRoot "..")
$PkgJson = Get-Content (Join-Path $Root "package.json") -Raw | ConvertFrom-Json
$Version = $PkgJson.version
$MsixVersion = if ($Version -match '^\d+\.\d+\.\d+$') { "$Version.0" } elseif ($Version -match '^\d+\.\d+\.\d+\.\d+$') { $Version } else { throw "Unsupported version format for MSIX: $Version" }

$StageRoot = Join-Path $Root "apps\desktop\src-tauri\msix-stage"
$ReleaseDir = Join-Path $Root "target\release"
$DistDir = Join-Path $Root "dist"

Write-Host "==> Packaging Zing v$Version ($MsixVersion) MSIX for Microsoft Store (x64)" -ForegroundColor Cyan

# Cross-manifest version parity guard
$CargoTomlText = Get-Content (Join-Path $Root "Cargo.toml") -Raw
if ($CargoTomlText -notmatch "(?m)^version\s*=\s*`"$([regex]::Escape($Version))`"") {
    throw "Version mismatch: Cargo.toml workspace.package.version does not match package.json ($Version)"
}
$TauriConf = Get-Content (Join-Path $Root "apps\desktop\src-tauri\tauri.conf.json") -Raw | ConvertFrom-Json
if ($TauriConf.version -ne $Version) {
    throw "Version mismatch: tauri.conf.json ($($TauriConf.version)) != package.json ($Version)"
}
foreach ($pkgRel in @("apps\desktop\package.json", "apps\extension\package.json", "packages\protocol\package.json")) {
    $subPkg = Get-Content (Join-Path $Root $pkgRel) -Raw | ConvertFrom-Json
    if ($subPkg.version -ne $Version) {
        throw "Version mismatch: $pkgRel ($($subPkg.version)) != root package.json ($Version)"
    }
}
$ManifestFactoryText = Get-Content (Join-Path $Root "apps\extension\src\shared\manifest-factory.mjs") -Raw
if ($ManifestFactoryText -notmatch "version:\s*`"$([regex]::Escape($Version))`"") {
    throw "Version mismatch: apps\extension\src\shared\manifest-factory.mjs does not match package.json ($Version)"
}

# Locate Windows 10/11 SDK tools (makeappx.exe, makepri.exe, signtool.exe)
function Find-SdkTool {
    param([Parameter(Mandatory = $true)][string]$ToolName)
    $kitsRoot = Join-Path ${env:ProgramFiles(x86)} "Windows Kits\10\bin"
    if (Test-Path $kitsRoot) {
        $match = Get-ChildItem -Path $kitsRoot -Filter $ToolName -Recurse -File -ErrorAction SilentlyContinue |
            Where-Object { $_.FullName -match '\\x64\\' } |
            Sort-Object FullName -Descending |
            Select-Object -First 1
        if ($match) { return $match.FullName }
    }
    $cmd = Get-Command $ToolName -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }
    throw "Required Windows SDK tool '$ToolName' not found under '$kitsRoot' or PATH."
}

$MakePri = Find-SdkTool "makepri.exe"
$MakeAppx = Find-SdkTool "makeappx.exe"
Write-Host "    Using SDK makepri : $MakePri" -ForegroundColor DarkGray
Write-Host "    Using SDK makeappx: $MakeAppx" -ForegroundColor DarkGray

if (-not $SkipFrontendBuild) {
    Write-Host "==> Building TypeScript desktop UI & browser extensions..." -ForegroundColor Cyan
    Push-Location $Root
    try {
        npm.cmd run build
        if ($LASTEXITCODE -ne 0) { throw "Frontend/extension build failed" }
    } finally {
        Pop-Location
    }
}

if (-not $SkipRustBuild) {
    Write-Host "==> Building Rust release binaries (zing-desktop, zing, idmctl, zing-nmh)..." -ForegroundColor Cyan
    Push-Location $Root
    try {
        cargo build --release --workspace --bins
        if ($LASTEXITCODE -ne 0) { throw "Cargo release build failed" }
    } finally {
        Pop-Location
    }
}

# Stage payload into apps/desktop/src-tauri/msix-stage
Write-Host "==> Staging MSIX payload..." -ForegroundColor Cyan
if (Test-Path $StageRoot) { Remove-Item $StageRoot -Recurse -Force }
$StageBin = Join-Path $StageRoot "bin"
$StageTools = Join-Path $StageRoot "tools"
$StageExt = Join-Path $StageRoot "extension"
$StageAssets = Join-Path $StageRoot "Assets"
New-Item -ItemType Directory -Path $StageBin, $StageTools, $StageExt, $StageAssets -Force | Out-Null

$DesktopExe = Join-Path $ReleaseDir "zing-desktop.exe"
if (-not (Test-Path $DesktopExe)) { throw "Expected release binary not found: $DesktopExe" }
Copy-Item $DesktopExe (Join-Path $StageRoot "zing-desktop.exe") -Force

$CompanionBins = @("zing.exe", "idmctl.exe", "zing-nmh.exe")
$ForbiddenBundledTools = @("yt-dlp.exe", "deno.exe")
foreach ($bin in $CompanionBins) {
    $src = Join-Path $ReleaseDir $bin
    if (-not (Test-Path $src)) { throw "Expected release binary not found: $src" }
    Copy-Item $src (Join-Path $StageBin $bin) -Force
}

$LicensePath = Join-Path $Root "LICENSE"
if (-not (Test-Path $LicensePath)) { throw "Required root LICENSE not found at $LicensePath" }
Copy-Item $LicensePath (Join-Path $StageRoot "LICENSE") -Force

$NoticePath = Join-Path $Root "NOTICE.txt"
if (-not (Test-Path $NoticePath)) { throw "Required root NOTICE.txt not found at $NoticePath" }
Copy-Item $NoticePath (Join-Path $StageRoot "NOTICE.txt") -Force

$BundledResourcesTools = Join-Path $Root "apps\desktop\src-tauri\resources\tools"
if (-not (Test-Path $BundledResourcesTools)) { throw "Bundled media tools directory not found: $BundledResourcesTools" }
foreach ($requiredTool in @("ffmpeg.exe", "ffprobe.exe", "qjs.exe")) {
    if (-not (Test-Path (Join-Path $BundledResourcesTools $requiredTool))) {
        throw "Required bundled media tool missing: $requiredTool"
    }
}
foreach ($dllPattern in @("avcodec-*.dll", "avfilter-*.dll", "avformat-*.dll", "avutil-*.dll", "swresample-*.dll", "swscale-*.dll")) {
    if (-not (Get-ChildItem -Path $BundledResourcesTools -Filter $dllPattern -File -ErrorAction SilentlyContinue)) {
        throw "Required FFmpeg LGPL DLL matching '$dllPattern' missing in $BundledResourcesTools"
    }
}
foreach ($toolDoc in @("COPYING.LGPLv2.1", "COPYING.libvpx", "COPYING.dav1d", "NOTICE.txt")) {
    if (-not (Test-Path (Join-Path $BundledResourcesTools $toolDoc))) {
        throw "Required media tools license/notice file missing: $toolDoc in $BundledResourcesTools"
    }
}
Get-ChildItem -Path $BundledResourcesTools -File | Where-Object {
    $_.Name -ne ".gitkeep" -and $_.Name -notlike "*.tar.*" -and ($ForbiddenBundledTools -notcontains $_.Name)
} | ForEach-Object {
    Copy-Item $_.FullName (Join-Path $StageTools $_.Name) -Force
}

$ExtDist = Join-Path $Root "apps\extension\dist"
$ChromeExtSrc = Join-Path $ExtDist "chrome"
if (-not (Test-Path $ChromeExtSrc)) { throw "Expected built Chrome extension not found: $ChromeExtSrc" }
$ChromeManifest = Get-Content (Join-Path $ChromeExtSrc "manifest.json") -Raw | ConvertFrom-Json
if ($ChromeManifest.version -ne $Version) {
    throw "Built Chrome extension manifest version mismatch: $($ChromeManifest.version) != $Version"
}
Copy-Item $ChromeExtSrc (Join-Path $StageExt "chrome") -Recurse -Force

$SignedFirefoxXpi = Join-Path $Root "apps\extension\signed\zing-extension-firefox.xpi"
$FirefoxXpiDest = Join-Path $StageExt "zing-extension-firefox.xpi"
if (Test-Path $SignedFirefoxXpi) {
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $xpiZip = [System.IO.Compression.ZipFile]::OpenRead($SignedFirefoxXpi)
    try {
        $manifestEntry = $xpiZip.GetEntry("manifest.json")
        if (-not $manifestEntry) { throw "Signed Firefox XPI '$SignedFirefoxXpi' is missing manifest.json" }
        $reader = New-Object System.IO.StreamReader($manifestEntry.Open())
        try {
            $xpiManifest = $reader.ReadToEnd() | ConvertFrom-Json
        } finally {
            $reader.Dispose()
        }
        if ($xpiManifest.version -ne $Version) {
            if ($AllowOlderSignedXpi) {
                Write-Host "    WARNING: Reusing Mozilla-signed Firefox XPI (v$($xpiManifest.version)) for Zing v$Version via -AllowOlderSignedXpi" -ForegroundColor Yellow
            } else {
                throw "Stale signed Firefox XPI: '$SignedFirefoxXpi' has manifest version '$($xpiManifest.version)' != '$Version'."
            }
        }
    } finally {
        $xpiZip.Dispose()
    }
    Write-Host "    Using Mozilla-signed Firefox XPI (v$Version verified): $SignedFirefoxXpi" -ForegroundColor Green
    Copy-Item $SignedFirefoxXpi $FirefoxXpiDest -Force
} else {
    $FirefoxExtSrc = Join-Path $ExtDist "firefox"
    if (-not (Test-Path $FirefoxExtSrc)) { throw "Expected built Firefox extension not found: $FirefoxExtSrc" }
    Add-Type -AssemblyName System.IO.Compression
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $resolvedRoot = (Resolve-Path $FirefoxExtSrc).Path.TrimEnd('\', '/')
    $archive = [System.IO.Compression.ZipFile]::Open($FirefoxXpiDest, [System.IO.Compression.ZipArchiveMode]::Create)
    try {
        Get-ChildItem -Path $resolvedRoot -Recurse -File | ForEach-Object {
            $rel = $_.FullName.Substring($resolvedRoot.Length + 1).Replace('\', '/')
            [System.IO.Compression.ZipFileExtensions]::CreateEntryFromFile($archive, $_.FullName, $rel, [System.IO.Compression.CompressionLevel]::Optimal) | Out-Null
        }
    } finally {
        $archive.Dispose()
    }
}

# Generate required Microsoft Store visual PNG assets from apps/desktop/src-tauri/icons/icon.png
Write-Host "==> Generating Microsoft Store visual assets..." -ForegroundColor Cyan
$SourceIconPath = Join-Path $Root "apps\desktop\src-tauri\icons\icon.png"
if (-not (Test-Path $SourceIconPath)) { throw "Source PNG icon not found: $SourceIconPath" }

Add-Type -AssemblyName System.Drawing
$SourceIcon = [System.Drawing.Image]::FromFile($SourceIconPath)
try {
    function Save-CenteredPng {
        param(
            [Parameter(Mandatory = $true)][string]$OutFile,
            [Parameter(Mandatory = $true)][int]$CanvasWidth,
            [Parameter(Mandatory = $true)][int]$CanvasHeight,
            [double]$IconScale = 1.0
        )
        $bmp = New-Object System.Drawing.Bitmap($CanvasWidth, $CanvasHeight, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
        $g = [System.Drawing.Graphics]::FromImage($bmp)
        try {
            $g.Clear([System.Drawing.Color]::Transparent)
            $g.SmoothingMode = [System.Drawing.Drawing2D.SmoothingMode]::HighQuality
            $g.InterpolationMode = [System.Drawing.Drawing2D.InterpolationMode]::HighQualityBicubic
            $g.PixelOffsetMode = [System.Drawing.Drawing2D.PixelOffsetMode]::HighQuality
            $side = [int][Math]::Round([Math]::Min($CanvasWidth, $CanvasHeight) * $IconScale)
            $x = [int][Math]::Floor(($CanvasWidth - $side) / 2)
            $y = [int][Math]::Floor(($CanvasHeight - $side) / 2)
            $g.DrawImage($SourceIcon, $x, $y, $side, $side)
        } finally {
            $g.Dispose()
        }
        $bmp.Save($OutFile, [System.Drawing.Imaging.ImageFormat]::Png)
        $bmp.Dispose()
    }

    # StoreLogo (50x50 + scale-200)
    Save-CenteredPng -OutFile (Join-Path $StageAssets "StoreLogo.png") -CanvasWidth 50 -CanvasHeight 50 -IconScale 0.92
    Save-CenteredPng -OutFile (Join-Path $StageAssets "StoreLogo.scale-200.png") -CanvasWidth 100 -CanvasHeight 100 -IconScale 0.92

    # Square44x44Logo (standard + scale-200 + unplated target sizes for crisp taskbar/Start icons)
    Save-CenteredPng -OutFile (Join-Path $StageAssets "Square44x44Logo.png") -CanvasWidth 44 -CanvasHeight 44 -IconScale 0.92
    Save-CenteredPng -OutFile (Join-Path $StageAssets "Square44x44Logo.scale-200.png") -CanvasWidth 88 -CanvasHeight 88 -IconScale 0.92
    foreach ($sz in @(16, 24, 32, 48, 256)) {
        Save-CenteredPng -OutFile (Join-Path $StageAssets "Square44x44Logo.targetsize-$sz.png") -CanvasWidth $sz -CanvasHeight $sz -IconScale 0.94
        Save-CenteredPng -OutFile (Join-Path $StageAssets "Square44x44Logo.altform-unplated_targetsize-$sz.png") -CanvasWidth $sz -CanvasHeight $sz -IconScale 0.94
    }

    # Tiles & SplashScreen
    Save-CenteredPng -OutFile (Join-Path $StageAssets "Square71x71Logo.png") -CanvasWidth 71 -CanvasHeight 71 -IconScale 0.72
    Save-CenteredPng -OutFile (Join-Path $StageAssets "Square71x71Logo.scale-200.png") -CanvasWidth 142 -CanvasHeight 142 -IconScale 0.72

    Save-CenteredPng -OutFile (Join-Path $StageAssets "Square150x150Logo.png") -CanvasWidth 150 -CanvasHeight 150 -IconScale 0.62
    Save-CenteredPng -OutFile (Join-Path $StageAssets "Square150x150Logo.scale-200.png") -CanvasWidth 300 -CanvasHeight 300 -IconScale 0.62

    Save-CenteredPng -OutFile (Join-Path $StageAssets "Wide310x150Logo.png") -CanvasWidth 310 -CanvasHeight 150 -IconScale 0.64
    Save-CenteredPng -OutFile (Join-Path $StageAssets "Wide310x150Logo.scale-200.png") -CanvasWidth 620 -CanvasHeight 300 -IconScale 0.64

    Save-CenteredPng -OutFile (Join-Path $StageAssets "Square310x310Logo.png") -CanvasWidth 310 -CanvasHeight 310 -IconScale 0.50
    Save-CenteredPng -OutFile (Join-Path $StageAssets "Square310x310Logo.scale-200.png") -CanvasWidth 620 -CanvasHeight 620 -IconScale 0.50

    Save-CenteredPng -OutFile (Join-Path $StageAssets "SplashScreen.png") -CanvasWidth 620 -CanvasHeight 300 -IconScale 0.55
    Save-CenteredPng -OutFile (Join-Path $StageAssets "SplashScreen.scale-200.png") -CanvasWidth 1240 -CanvasHeight 600 -IconScale 0.55
} finally {
    $SourceIcon.Dispose()
}

# XML-escape helper for manifest attributes/elements
function Escape-Xml {
    param([Parameter(Mandatory = $true)][string]$Text)
    return [System.Security.SecurityElement]::Escape($Text)
}

$EscIdentityName = Escape-Xml $IdentityName
$EscPublisher = Escape-Xml $Publisher
$EscPublisherDisplay = Escape-Xml $PublisherDisplayName
$EscDisplayName = Escape-Xml $DisplayName
$EscDescription = Escape-Xml $TauriConf.bundle.shortDescription

$AppxManifest = @"
<?xml version="1.0" encoding="utf-8"?>
<Package
  xmlns="http://schemas.microsoft.com/appx/manifest/foundation/windows10"
  xmlns:uap="http://schemas.microsoft.com/appx/manifest/uap/windows10"
  xmlns:uap5="http://schemas.microsoft.com/appx/manifest/uap/windows10/5"
  xmlns:desktop="http://schemas.microsoft.com/appx/manifest/desktop/windows10"
  xmlns:rescap="http://schemas.microsoft.com/appx/manifest/foundation/windows10/restrictedcapabilities"
  IgnorableNamespaces="uap uap5 desktop rescap">

  <Identity
    Name="$EscIdentityName"
    Publisher="$EscPublisher"
    Version="$MsixVersion"
    ProcessorArchitecture="x64" />

  <Properties>
    <DisplayName>$EscDisplayName</DisplayName>
    <PublisherDisplayName>$EscPublisherDisplay</PublisherDisplayName>
    <Logo>Assets\StoreLogo.png</Logo>
  </Properties>

  <Dependencies>
    <TargetDeviceFamily Name="Windows.Desktop" MinVersion="10.0.19041.0" MaxVersionTested="10.0.26100.0" />
  </Dependencies>

  <Resources>
    <Resource Language="en-US" />
  </Resources>

  <Applications>
    <Application
      Id="ZingDesktop"
      Executable="zing-desktop.exe"
      EntryPoint="Windows.FullTrustApplication">
      <uap:VisualElements
        DisplayName="$EscDisplayName"
        Description="$EscDescription"
        BackgroundColor="transparent"
        Square150x150Logo="Assets\Square150x150Logo.png"
        Square44x44Logo="Assets\Square44x44Logo.png">
        <uap:DefaultTile
          Wide310x150Logo="Assets\Wide310x150Logo.png"
          Square71x71Logo="Assets\Square71x71Logo.png"
          Square310x310Logo="Assets\Square310x310Logo.png">
          <uap:ShowNameOnTiles>
            <uap:ShowOn Tile="square150x150Logo" />
            <uap:ShowOn Tile="wide310x150Logo" />
            <uap:ShowOn Tile="square310x310Logo" />
          </uap:ShowNameOnTiles>
        </uap:DefaultTile>
        <uap:SplashScreen Image="Assets\SplashScreen.png" />
      </uap:VisualElements>
      <Extensions>
        <uap:Extension Category="windows.fileTypeAssociation">
          <uap:FileTypeAssociation Name="torrent">
            <uap:DisplayName>BitTorrent File</uap:DisplayName>
            <uap:SupportedFileTypes>
              <uap:FileType>.torrent</uap:FileType>
            </uap:SupportedFileTypes>
          </uap:FileTypeAssociation>
        </uap:Extension>
        <uap:Extension Category="windows.protocol">
          <uap:Protocol Name="magnet">
            <uap:DisplayName>Magnet URI</uap:DisplayName>
          </uap:Protocol>
        </uap:Extension>
      </Extensions>
    </Application>
    <Application
      Id="ZingNmh"
      Executable="bin\zing-nmh.exe"
      EntryPoint="Windows.FullTrustApplication">
      <uap:VisualElements
        DisplayName="$EscDisplayName Native Messaging Host"
        Description="$EscDescription"
        BackgroundColor="transparent"
        Square150x150Logo="Assets\Square150x150Logo.png"
        Square44x44Logo="Assets\Square44x44Logo.png"
        AppListEntry="none" />
      <Extensions>
        <uap5:Extension Category="windows.appExecutionAlias">
          <uap5:AppExecutionAlias>
            <uap5:ExecutionAlias Alias="zing-nmh.exe" />
          </uap5:AppExecutionAlias>
        </uap5:Extension>
      </Extensions>
    </Application>
    <Application
      Id="ZingCli"
      Executable="bin\zing.exe"
      EntryPoint="Windows.FullTrustApplication">
      <uap:VisualElements
        DisplayName="$EscDisplayName CLI"
        Description="$EscDescription"
        BackgroundColor="transparent"
        Square150x150Logo="Assets\Square150x150Logo.png"
        Square44x44Logo="Assets\Square44x44Logo.png"
        AppListEntry="none" />
      <Extensions>
        <uap5:Extension Category="windows.appExecutionAlias">
          <uap5:AppExecutionAlias>
            <uap5:ExecutionAlias Alias="zing.exe" />
          </uap5:AppExecutionAlias>
        </uap5:Extension>
      </Extensions>
    </Application>
    <Application
      Id="ZingIdmctl"
      Executable="bin\idmctl.exe"
      EntryPoint="Windows.FullTrustApplication">
      <uap:VisualElements
        DisplayName="$EscDisplayName idmctl"
        Description="$EscDescription"
        BackgroundColor="transparent"
        Square150x150Logo="Assets\Square150x150Logo.png"
        Square44x44Logo="Assets\Square44x44Logo.png"
        AppListEntry="none" />
      <Extensions>
        <uap5:Extension Category="windows.appExecutionAlias">
          <uap5:AppExecutionAlias>
            <uap5:ExecutionAlias Alias="idmctl.exe" />
          </uap5:AppExecutionAlias>
        </uap5:Extension>
      </Extensions>
    </Application>
  </Applications>

  <Capabilities>
    <Capability Name="internetClient" />
    <rescap:Capability Name="runFullTrust" />
  </Capabilities>
</Package>
"@

$ManifestPath = Join-Path $StageRoot "AppxManifest.xml"
$Utf8NoBom = New-Object System.Text.UTF8Encoding($false)
[System.IO.File]::WriteAllText($ManifestPath, $AppxManifest, $Utf8NoBom)
[xml]$null = [System.IO.File]::ReadAllText($ManifestPath)

# Generate resources.pri using a temporary priconfig.xml outside StageRoot
$TempPriConfig = Join-Path ([System.IO.Path]::GetTempPath()) ("zing_priconfig_" + [System.Guid]::NewGuid().ToString("N") + ".xml")
try {
    Write-Host "==> Generating Package Resource Index (resources.pri)..." -ForegroundColor Cyan
    & $MakePri createconfig /cf $TempPriConfig /dq lang-en-US_scale-100 /o | Out-Host
    if ($LASTEXITCODE -ne 0) { throw "makepri createconfig failed ($LASTEXITCODE)" }

    # Remove <packaging> auto-split block so all scale/language assets stay in a single resources.pri
    $priXml = Get-Content $TempPriConfig -Raw
    $priXml = [regex]::Replace($priXml, '(?s)<packaging>.*?</packaging>', '')
    [System.IO.File]::WriteAllText($TempPriConfig, $priXml, $Utf8NoBom)

    & $MakePri new /pr $StageRoot /cf $TempPriConfig /mn $ManifestPath /of (Join-Path $StageRoot "resources.pri") /o | Out-Host
    if ($LASTEXITCODE -ne 0) { throw "makepri new failed ($LASTEXITCODE)" }
} finally {
    if (Test-Path $TempPriConfig) { Remove-Item $TempPriConfig -Force -ErrorAction SilentlyContinue }
}

New-Item -ItemType Directory -Path $DistDir -Force | Out-Null
$OutMsix = Join-Path $DistDir "Zing_${Version}_x64.msix"
if (Test-Path $OutMsix) { Remove-Item $OutMsix -Force }

Write-Host "==> Packing MSIX archive via makeappx.exe..." -ForegroundColor Cyan
& $MakeAppx pack /d $StageRoot /p $OutMsix /o | Out-Host
if ($LASTEXITCODE -ne 0) { throw "makeappx pack failed ($LASTEXITCODE)" }

if ($SignDevCert) {
    $SignTool = Find-SdkTool "signtool.exe"
    Write-Host "==> Signing MSIX with local self-signed dev certificate ($Publisher)..." -ForegroundColor Cyan
    $Cert = Get-ChildItem Cert:\CurrentUser\My -CodeSigningCert | Where-Object { $_.Subject -eq $Publisher } | Select-Object -First 1
    if (-not $Cert) {
        $Cert = New-SelfSignedCertificate -Type Custom -Subject $Publisher -KeyUsage DigitalSignature -FriendlyName "Zing Local MSIX Dev Cert" -CertStoreLocation "Cert:\CurrentUser\My" -TextExtension @("2.5.29.37={text}1.3.6.1.5.5.7.3.3", "2.5.29.19={text}")
    }
    & $SignTool sign /fd SHA256 /sha1 $Cert.Thumbprint $OutMsix | Out-Host
    if ($LASTEXITCODE -ne 0) { throw "signtool failed ($LASTEXITCODE)" }
    Write-Host "    Signed with thumbprint $($Cert.Thumbprint) (note: install cert in Trusted People / Trusted Root only for local sideload testing)." -ForegroundColor Yellow
}

# Clean up staging directory after successful pack
Remove-Item $StageRoot -Recurse -Force -ErrorAction SilentlyContinue

# Update dist\SHA256SUMS.txt across strictly current-version release artifacts
$EscVer = [regex]::Escape($Version)
$ReleaseFiles = Get-ChildItem -Path $DistDir -File | Where-Object {
    $_.Name -ne "SHA256SUMS.txt" -and (
        $_.Name -eq "Zing-Extension-v$Version-chrome.zip" -or
        $_.Name -eq "Zing-Extension-v$Version-firefox.xpi" -or
        $_.Name -eq "Zing-v$Version-windows-x64-portable.zip" -or
        $_.Name -eq "Zing_${Version}_x64.msix" -or
        $_.Name -match "_$EscVer.*\.(exe|msi)$"
    )
} | Sort-Object Name
if ($ReleaseFiles) {
    $ShaLines = foreach ($f in $ReleaseFiles) {
        $hash = (Get-FileHash -Path $f.FullName -Algorithm SHA256).Hash.ToLowerInvariant()
        "$hash  $($f.Name)"
    }
    Set-Content -Path (Join-Path $DistDir "SHA256SUMS.txt") -Value $ShaLines -Encoding Ascii
    Write-Host "    SHA256SUMS.txt updated ($(@($ReleaseFiles).Count) artifacts)" -ForegroundColor Green
}

Write-Host "==> MSIX package ready: $OutMsix" -ForegroundColor Green
