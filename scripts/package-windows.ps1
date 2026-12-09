<#
.SYNOPSIS
    Packages Zing for Windows: NSIS (.exe), WiX (.msi), and Portable (.zip).
.DESCRIPTION
    1. Builds @zing/desktop frontend and @zing/extension (Chrome MV3 + Firefox WebExtension).
    2. Compiles release binaries: zing-desktop.exe, zing.exe, idmctl.exe, zing-nmh.exe.
    3. Stages CLI, Native Messaging Host, and extension assets into apps/desktop/src-tauri/bundle-stage/.
    4. Builds NSIS (.exe) and WiX (.msi) installers via Tauri v2 bundler (unless -PortableOnly is specified).
    5. Creates dist/Zing-v<version>-windows-x64-portable.zip containing portable.marker for self-contained usage.
#>
[CmdletBinding()]
param(
    [switch]$PortableOnly,
    [switch]$SkipFrontendBuild,
    [switch]$SkipRustBuild,
    [switch]$AllowOlderSignedXpi
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$Root = Resolve-Path (Join-Path $PSScriptRoot "..")
$PkgJson = Get-Content (Join-Path $Root "package.json") -Raw | ConvertFrom-Json
$Version = $PkgJson.version
$StageRoot = Join-Path $Root "apps\desktop\src-tauri\bundle-stage"
$ReleaseDir = Join-Path $Root "target\release"
$DistDir = Join-Path $Root "dist"

Write-Host "==> Packaging Zing v$Version for Windows (x64)" -ForegroundColor Cyan

# Cross-manifest version parity guard: ensure every Cargo, Tauri, and package.json matches $Version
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

# Stage bundled sidecar executables & browser extension assets
Write-Host "==> Staging companion binaries and extension assets..." -ForegroundColor Cyan
if (Test-Path $StageRoot) { Remove-Item $StageRoot -Recurse -Force }
try {
$StageBin = Join-Path $StageRoot "bin"
$StageExt = Join-Path $StageRoot "extension"
New-Item -ItemType Directory -Path $StageBin -Force | Out-Null
New-Item -ItemType Directory -Path $StageExt -Force | Out-Null

$CompanionBins = @("zing.exe", "idmctl.exe", "zing-nmh.exe")
# Explicitly keep `yt-dlp.exe` unbundled (fetched on demand with SHA-256 verification into
# %LOCALAPPDATA%\Zing\bin\) and purge any stale legacy `deno.exe`.
$ForbiddenBundledTools = @("yt-dlp.exe", "deno.exe")
foreach ($bin in $CompanionBins) {
    $src = Join-Path $ReleaseDir $bin
    if (-not (Test-Path $src)) {
        throw "Expected release binary not found: $src"
    }
    Copy-Item $src (Join-Path $StageBin $bin) -Force
}
if (Test-Path (Join-Path $Root "LICENSE")) {
    Copy-Item (Join-Path $Root "LICENSE") (Join-Path $StageRoot "LICENSE") -Force
} else {
    throw "Required root LICENSE not found at $(Join-Path $Root 'LICENSE')"
}
if (Test-Path (Join-Path $Root "NOTICE.txt")) {
    Copy-Item (Join-Path $Root "NOTICE.txt") (Join-Path $StageRoot "NOTICE.txt") -Force
} else {
    throw "Required root NOTICE.txt not found at $(Join-Path $Root 'NOTICE.txt')"
}
foreach ($tool in $ForbiddenBundledTools) {
    $stagedTool = Join-Path $StageBin $tool
    if (Test-Path $stagedTool) {
        Remove-Item $stagedTool -Force
    }
}

$BundledResourcesTools = Join-Path $Root "apps\desktop\src-tauri\resources\tools"
if (-not (Test-Path $BundledResourcesTools)) {
    throw "Bundled media tools directory not found: $BundledResourcesTools"
}
foreach ($requiredTool in @("ffmpeg.exe", "ffprobe.exe", "qjs.exe")) {
    $reqPath = Join-Path $BundledResourcesTools $requiredTool
    if (-not (Test-Path $reqPath)) {
        throw "Required bundled media tool missing: $reqPath"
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
$ForbiddenBundledArchives = Get-ChildItem -Path (Join-Path $Root "apps\desktop\src-tauri") -Recurse -File -Include "*.tar.xz", "*.tar.gz" -ErrorAction SilentlyContinue
if ($ForbiddenBundledArchives) {
    $badArchives = ($ForbiddenBundledArchives | ForEach-Object { $_.FullName }) -join ", "
    throw "Forbidden source tarball(s) found inside src-tauri ($badArchives); remove before packaging."
}
foreach ($tool in $ForbiddenBundledTools) {
    $forbiddenResource = Join-Path $BundledResourcesTools $tool
    if (Test-Path $forbiddenResource) {
        throw "Forbidden unbundled tool found in bundled resources ($forbiddenResource); remove it before packaging."
    }
}

$ExtDist = Join-Path $Root "apps\extension\dist"
foreach ($browser in @("chrome", "firefox")) {
    $srcExt = Join-Path $ExtDist $browser
    if (-not (Test-Path $srcExt)) {
        throw "Expected built browser extension not found: $srcExt"
    }
    $builtManifestPath = Join-Path $srcExt "manifest.json"
    if (-not (Test-Path $builtManifestPath)) {
        throw "Built extension manifest missing: $builtManifestPath"
    }
    $builtManifest = Get-Content $builtManifestPath -Raw | ConvertFrom-Json
    if ($builtManifest.version -ne $Version) {
        throw "Built extension manifest version mismatch ($browser): $($builtManifest.version) != $Version"
    }
    Copy-Item $srcExt (Join-Path $StageExt $browser) -Recurse -Force
}

# Helper: creates a PKWARE-compliant ZIP/XPI archive using strictly forward-slash (`/`)
# entry paths (PowerShell's `Compress-Archive` emits Windows `\` separators, which Mozilla AMO rejects).
function New-ForwardSlashZip {
    param(
        [Parameter(Mandatory = $true)][string]$SourceDir,
        [Parameter(Mandatory = $true)][string]$DestinationPath
    )
    Add-Type -AssemblyName System.IO.Compression
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    if (Test-Path $DestinationPath) { Remove-Item $DestinationPath -Force }
    $resolvedRoot = (Resolve-Path $SourceDir).Path.TrimEnd('\', '/')
    $archive = [System.IO.Compression.ZipFile]::Open($DestinationPath, [System.IO.Compression.ZipArchiveMode]::Create)
    try {
        Get-ChildItem -Path $resolvedRoot -Recurse -File | ForEach-Object {
            $rel = $_.FullName.Substring($resolvedRoot.Length + 1).Replace('\', '/')
            [System.IO.Compression.ZipFileExtensions]::CreateEntryFromFile(
                $archive,
                $_.FullName,
                $rel,
                [System.IO.Compression.CompressionLevel]::Optimal
            ) | Out-Null
        }
    } finally {
        $archive.Dispose()
    }
}

# Also package root-level extension archives (Chrome .zip + Firefox .xpi) alongside unzipped folders.
# If a Mozilla-signed XPI exists at `apps\extension\signed\zing-extension-firefox.xpi`, use it verbatim!
New-Item -ItemType Directory -Path $DistDir -Force | Out-Null
$ChromeZipStage = Join-Path $StageExt "zing-extension-chrome.zip"
$FirefoxXpiStage = Join-Path $StageExt "zing-extension-firefox.xpi"
$SignedFirefoxXpi = Join-Path $Root "apps\extension\signed\zing-extension-firefox.xpi"
New-ForwardSlashZip -SourceDir (Join-Path $StageExt "chrome") -DestinationPath $ChromeZipStage
if (Test-Path $SignedFirefoxXpi) {
    # Validate embedded manifest.json version inside signed XPI so a stale v1.0.x XPI can never ship in v1.1.0+.
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $xpiZip = [System.IO.Compression.ZipFile]::OpenRead($SignedFirefoxXpi)
    try {
        $manifestEntry = $xpiZip.GetEntry("manifest.json")
        if (-not $manifestEntry) {
            throw "Signed Firefox XPI '$SignedFirefoxXpi' is missing manifest.json"
        }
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
                throw "Stale signed Firefox XPI: '$SignedFirefoxXpi' has manifest version '$($xpiManifest.version)' != '$Version'. Re-sign on AMO before packaging."
            }
        }
    } finally {
        $xpiZip.Dispose()
    }
    Write-Host "    Using Mozilla-signed Firefox XPI (v$Version verified): $SignedFirefoxXpi" -ForegroundColor Green
    Copy-Item $SignedFirefoxXpi $FirefoxXpiStage -Force
} else {
    New-ForwardSlashZip -SourceDir (Join-Path $StageExt "firefox") -DestinationPath $FirefoxXpiStage
}
Copy-Item $ChromeZipStage (Join-Path $DistDir "Zing-Extension-v$Version-chrome.zip") -Force
Copy-Item $FirefoxXpiStage (Join-Path $DistDir "Zing-Extension-v$Version-firefox.xpi") -Force

# Build Portable ZIP profile
Write-Host "==> Creating Portable ZIP package..." -ForegroundColor Cyan
$PortableDir = Join-Path $DistDir "Zing-v$Version-windows-x64-portable"
$PortableZip = Join-Path $DistDir "Zing-v$Version-windows-x64-portable.zip"
if (Test-Path $PortableDir) { Remove-Item $PortableDir -Recurse -Force }
if (Test-Path $PortableZip) { Remove-Item $PortableZip -Force }

New-Item -ItemType Directory -Path (Join-Path $PortableDir "bin") -Force | Out-Null
New-Item -ItemType Directory -Path (Join-Path $PortableDir "tools") -Force | Out-Null
New-Item -ItemType Directory -Path (Join-Path $PortableDir "extension") -Force | Out-Null

Copy-Item (Join-Path $ReleaseDir "zing-desktop.exe") (Join-Path $PortableDir "zing-desktop.exe") -Force
foreach ($bin in $CompanionBins) {
    Copy-Item (Join-Path $StageBin $bin) (Join-Path $PortableDir "bin\$bin") -Force
}
Get-ChildItem -Path $BundledResourcesTools -File | Where-Object {
    $_.Name -ne ".gitkeep" -and $_.Name -notlike "*.tar.*" -and ($ForbiddenBundledTools -notcontains $_.Name)
} | ForEach-Object {
    Copy-Item $_.FullName (Join-Path $PortableDir "tools\$($_.Name)") -Force
}
Copy-Item (Join-Path $StageExt "chrome") (Join-Path $PortableDir "extension\chrome") -Recurse -Force
Copy-Item $FirefoxXpiStage (Join-Path $PortableDir "extension\zing-extension-firefox.xpi") -Force
if (Test-Path (Join-Path $Root "README.md")) {
    Copy-Item (Join-Path $Root "README.md") (Join-Path $PortableDir "README.md") -Force
}
Copy-Item (Join-Path $Root "LICENSE") (Join-Path $PortableDir "LICENSE") -Force
Copy-Item (Join-Path $Root "NOTICE.txt") (Join-Path $PortableDir "NOTICE.txt") -Force
# Portable marker instructs zing-desktop.exe to store state.db & logs in .\data\
Set-Content -Path (Join-Path $PortableDir "portable.marker") -Value "portable=true" -Encoding Ascii

New-ForwardSlashZip -SourceDir $PortableDir -DestinationPath $PortableZip
Remove-Item $PortableDir -Recurse -Force
Write-Host "    Portable archive ready: $PortableZip" -ForegroundColor Green

# Build NSIS (.exe) + WiX (.msi) installers via Tauri v2 CLI
if (-not $PortableOnly) {
    # Guard against Tauri WiX auto-harvesting stray DLLs (e.g., legacy WinUI `zing_bridge.dll`) from target\release.
    $StaleWinUiDll = Join-Path $ReleaseDir "zing_bridge.dll"
    if (Test-Path $StaleWinUiDll) {
        Write-Host "    Removing stale legacy DLL before bundling: $StaleWinUiDll" -ForegroundColor Yellow
        Remove-Item $StaleWinUiDll -Force
    }
    $UnexpectedDlls = Get-ChildItem -Path $ReleaseDir -Filter "*.dll" -File -ErrorAction SilentlyContinue
    if ($UnexpectedDlls) {
        $names = ($UnexpectedDlls | ForEach-Object { $_.Name }) -join ", "
        throw "Unexpected DLL(s) found in target\release ($names); remove them before building WiX MSI."
    }

    Write-Host "==> Building NSIS (.exe) and WiX (.msi) installers via Tauri v2..." -ForegroundColor Cyan
    Push-Location (Join-Path $Root "apps\desktop")
    try {
        npx.cmd tauri build --bundles nsis,msi --config src-tauri/tauri.windows-bundle.conf.json
        if ($LASTEXITCODE -ne 0) { throw "Tauri Windows bundle build failed" }
    } finally {
        Pop-Location
    }
    Write-Host "    Installers generated under target\release\bundle\nsis and target\release\bundle\msi" -ForegroundColor Green

    # Stage installers matching $Version into dist\ alongside Portable ZIP and extension archives
    $NsisExe = Get-ChildItem -Path (Join-Path $ReleaseDir "bundle\nsis") -Filter "*$Version*.exe" -File -ErrorAction SilentlyContinue | Sort-Object LastWriteTime -Descending | Select-Object -First 1
    $WixMsi = Get-ChildItem -Path (Join-Path $ReleaseDir "bundle\msi") -Filter "*$Version*.msi" -File -ErrorAction SilentlyContinue | Sort-Object LastWriteTime -Descending | Select-Object -First 1
    if (-not $NsisExe) { throw "Expected NSIS installer for v$Version not found under target\release\bundle\nsis" }
    if (-not $WixMsi) { throw "Expected WiX MSI installer for v$Version not found under target\release\bundle\msi" }
    Copy-Item $NsisExe.FullName (Join-Path $DistDir $NsisExe.Name) -Force
    Copy-Item $WixMsi.FullName (Join-Path $DistDir $WixMsi.Name) -Force
}
} finally {
    if (Test-Path $StageRoot) { Remove-Item $StageRoot -Recurse -Force -ErrorAction SilentlyContinue }
}

# Generate SHA256SUMS.txt covering strictly current-version release artifacts in dist\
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
    if (-not [string]::IsNullOrWhiteSpace($env:ZING_UPDATE_PUBKEY_B64) -and -not (Test-Path (Join-Path $DistDir "SHA256SUMS.txt.sig"))) {
        Write-Warning "ZING_UPDATE_PUBKEY_B64 is set for release builds, but dist\SHA256SUMS.txt.sig has not been generated yet. Sign dist\SHA256SUMS.txt with the matching Ed25519 private key before publishing."
    }
}

Write-Host "==> Packaging complete." -ForegroundColor Cyan
