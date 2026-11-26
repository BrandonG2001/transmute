<#
.SYNOPSIS
    Build the Windows installer (dist\transmute-<version>-setup.exe).

.DESCRIPTION
    Runs scripts\package.ps1 to assemble dist\transmute, then compiles
    installer\transmute.iss with Inno Setup 6 (https://jrsoftware.org/isinfo.php).
    The version comes from Cargo.toml. -FfmpegDir, -AvcDir and -SkipBuild
    are passed through to package.ps1.

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File scripts\build_installer.ps1

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File scripts\build_installer.ps1 -SkipPackage
#>
param(
    # Use the existing dist\transmute instead of running package.ps1.
    [switch]$SkipPackage,
    # Path to ISCC.exe if it is not in a standard location or on PATH.
    [string]$Iscc,
    # Passed to package.ps1 (see there).
    [string]$FfmpegDir,
    [string]$AvcDir,
    [switch]$SkipBuild
)

$ErrorActionPreference = 'Stop'
$repo = Split-Path $PSScriptRoot -Parent
$sourceDir = Join-Path $repo 'dist\transmute'

# 1. Portable folder -----------------------------------------------------------
if (-not $SkipPackage) {
    $packageArgs = @{ OutDir = $sourceDir; SkipBuild = $SkipBuild }
    if ($FfmpegDir) { $packageArgs.FfmpegDir = $FfmpegDir }
    if ($AvcDir) { $packageArgs.AvcDir = $AvcDir }
    & (Join-Path $PSScriptRoot 'package.ps1') @packageArgs
}
if (-not (Test-Path (Join-Path $sourceDir 'transmute_gui.exe'))) {
    throw "$sourceDir is missing or incomplete (run without -SkipPackage)"
}

# 2. Inno Setup compiler -------------------------------------------------------
if (-not $Iscc) {
    $candidates = @(
        (Join-Path $env:LOCALAPPDATA 'Programs\Inno Setup 6\ISCC.exe'),
        (Join-Path ${env:ProgramFiles(x86)} 'Inno Setup 6\ISCC.exe'),
        (Join-Path $env:ProgramFiles 'Inno Setup 6\ISCC.exe')
    )
    $Iscc = $candidates | Where-Object { Test-Path $_ } | Select-Object -First 1
    if (-not $Iscc) { $Iscc = (Get-Command ISCC.exe -ErrorAction SilentlyContinue).Source }
}
if (-not $Iscc) { throw 'ISCC.exe not found. Install Inno Setup 6 (winget install JRSoftware.InnoSetup) or pass -Iscc' }

# 3. Version from Cargo.toml (first `version = "..."`, i.e. the [package] one) ----
$version = Select-String -Path (Join-Path $repo 'Cargo.toml') -Pattern '^version\s*=\s*"([^"]+)"' |
    Select-Object -First 1 | ForEach-Object { $_.Matches[0].Groups[1].Value }
if (-not $version) { throw 'Could not read the version from Cargo.toml' }

# 4. Compile -------------------------------------------------------------------
# ISCC rewrites resources in the finished .exe, which Defender's Controlled Folder
# Access (it protects Desktop, Documents, ...) blocks with "EndUpdateResource failed".
# Compile into %TEMP% and move the result instead.
$name = "transmute-$version-setup.exe"
$tempOut = Join-Path $env:TEMP 'transmute_installer'
New-Item -ItemType Directory -Force $tempOut | Out-Null
Write-Host "Compiling installer for version $version ..." -ForegroundColor Cyan
& $Iscc /Q "/DAppVersion=$version" "/DSourceDir=$sourceDir" "/DOutputDir=$tempOut" (Join-Path $repo 'installer\transmute.iss')
if ($LASTEXITCODE -ne 0) { throw 'Inno Setup compilation failed' }

$setup = Join-Path $repo "dist\$name"
Move-Item (Join-Path $tempOut $name) $setup -Force
Write-Host ("`nInstaller: $setup ({0:N0} MB)" -f ((Get-Item $setup).Length / 1MB)) -ForegroundColor Green
