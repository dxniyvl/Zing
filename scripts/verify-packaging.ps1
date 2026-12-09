[CmdletBinding()]
param()

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$Root = Resolve-Path (Join-Path $PSScriptRoot "..")
$PkgJson = Get-Content (Join-Path $Root "package.json") -Raw | ConvertFrom-Json
$Version = $PkgJson.version

Write-Host "==> Verifying packaging & NSIS hygiene for Zing v$Version" -ForegroundColor Cyan

# 1. PowerShell AST syntax checks
foreach ($scriptRel in @("scripts\package-windows.ps1", "scripts\package-msix.ps1", "scripts\verify-packaging.ps1")) {
    $full = Join-Path $Root $scriptRel
    $tokens = $null
    $errors = $null
    [void][System.Management.Automation.Language.Parser]::ParseFile($full, [ref]$tokens, [ref]$errors)
    if ($errors -and $errors.Count -gt 0) {
        throw "PowerShell syntax error(s) in ${scriptRel}: $($errors[0].Message)"
    }
}

# 2. Cross-manifest & manifest-factory version parity
$CargoTomlText = Get-Content (Join-Path $Root "Cargo.toml") -Raw
if ($CargoTomlText -notmatch "(?m)^version\s*=\s*`"$([regex]::Escape($Version))`"") {
    throw "Cargo.toml version mismatch vs $Version"
}
$TauriConf = Get-Content (Join-Path $Root "apps\desktop\src-tauri\tauri.conf.json") -Raw | ConvertFrom-Json
if ($TauriConf.version -ne $Version) {
    throw "tauri.conf.json version mismatch: $($TauriConf.version) != $Version"
}
foreach ($pkgRel in @("apps\desktop\package.json", "apps\extension\package.json", "packages\protocol\package.json")) {
    $sub = Get-Content (Join-Path $Root $pkgRel) -Raw | ConvertFrom-Json
    if ($sub.version -ne $Version) {
        throw "$pkgRel version mismatch: $($sub.version) != $Version"
    }
}
$FactoryText = Get-Content (Join-Path $Root "apps\extension\src\shared\manifest-factory.mjs") -Raw
if ($FactoryText -notmatch "version:\s*`"$([regex]::Escape($Version))`"") {
    throw "manifest-factory.mjs version mismatch vs $Version"
}

# 3. Required root & tool licenses + FFmpeg LGPL DLLs
foreach ($rootDoc in @("LICENSE", "NOTICE.txt")) {
    if (-not (Test-Path (Join-Path $Root $rootDoc))) {
        throw "Missing required root file: $rootDoc"
    }
}
$ToolsDir = Join-Path $Root "apps\desktop\src-tauri\resources\tools"
foreach ($bin in @("ffmpeg.exe", "ffprobe.exe", "qjs.exe")) {
    if (-not (Test-Path (Join-Path $ToolsDir $bin))) {
        throw "Missing required tool binary: $bin"
    }
}
foreach ($dllPattern in @("avcodec-*.dll", "avfilter-*.dll", "avformat-*.dll", "avutil-*.dll", "swresample-*.dll", "swscale-*.dll")) {
    if (-not (Get-ChildItem -Path $ToolsDir -Filter $dllPattern -File -ErrorAction SilentlyContinue)) {
        throw "Missing FFmpeg LGPL DLL matching $dllPattern"
    }
}
foreach ($doc in @("COPYING.LGPLv2.1", "COPYING.libvpx", "COPYING.dav1d", "NOTICE.txt")) {
    if (-not (Test-Path (Join-Path $ToolsDir $doc))) {
        throw "Missing tools license/notice file: $doc"
    }
}

# 4. NSIS hooks.nsh safety & cleanup checks
$HooksText = Get-Content (Join-Path $Root "apps\desktop\src-tauri\nsis\hooks.nsh") -Raw
if ($HooksText -match 'taskkill\s+/F\s+[^\r\n]*/IM\s+(ffmpeg|ffprobe|qjs)\.exe') {
    throw "hooks.nsh must not globally taskkill ffmpeg.exe / ffprobe.exe / qjs.exe"
}
foreach ($expected in @('Run" "Zing"', 'EBWebView', 'com.zing.downloader', 'ZING_STOP_SCOPED_PROCESSES')) {
    if ($HooksText -notmatch [regex]::Escape($expected)) {
        throw "hooks.nsh missing expected cleanup/scoping logic: $expected"
    }
}

# 5. Bundle & script hygiene checks
$BundleConf = Get-Content (Join-Path $Root "apps\desktop\src-tauri\tauri.windows-bundle.conf.json") -Raw
if ($BundleConf -notmatch '"bundle-stage/LICENSE"\s*:\s*"LICENSE"') {
    throw "tauri.windows-bundle.conf.json missing bundle-stage/LICENSE resource"
}
$PkgWinText = Get-Content (Join-Path $Root "scripts\package-windows.ps1") -Raw
if ($PkgWinText -match '(?m)^\s*Compress-Archive\b') {
    throw "package-windows.ps1 must use New-ForwardSlashZip instead of Compress-Archive"
}
if ($PkgWinText -notmatch 'finally\s*\{[^}]*Remove-Item \$StageRoot') {
    throw "package-windows.ps1 must clean up `$StageRoot in a finally block"
}

Write-Host "==> All packaging & NSIS checks passed." -ForegroundColor Green
