<#
.SYNOPSIS
    Build a standalone (portable) copy of transmute that runs without Any Video Converter.

.DESCRIPTION
    Creates this layout (default: <repo>\dist\transmute):

        transmute\
          transmute.exe         command-line tool
          transmute_gui.exe     desktop app
          data\profiles.xml     profile catalog (from -AvcDir)
          data\profile_defaults.ini   your default values (from config\profile_defaults.ini)
          tools\ffmpeg.exe      FFmpeg   (from -FfmpegDir)
          tools\ffprobe.exe     FFprobe  (from -FfmpegDir)
          tools\yt-dlp.exe      downloader (AVC's auto-updated copy if present)
          tools\mac.exe         Monkey's Audio encoder for .ape output (from -AvcDir)

    Both programs look in data\ and tools\ next to themselves before anything
    else (see src\install.rs), so the folder can be copied anywhere. Another
    FFmpeg can still be chosen at run time: `transmute --ffmpeg <path>` or the
    GUI's "FFmpeg: Choose...".

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File scripts\package.ps1

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File scripts\package.ps1 -FfmpegDir D:\ffmpeg\bin -OutDir D:\Apps\transmute
#>
param(
    # Folder containing ffmpeg.exe and ffprobe.exe (a "bin" sub-folder is also checked).
    [string]$FfmpegDir = 'C:\Program Files (x86)\ffmpeg',
    # Folder laid out like an Any Video Converter install: data\profiles.xml and
    # gnu\mac.exe (gnu\yt-dlp.exe is a fallback). An AVC install itself also works:
    # -AvcDir 'C:\Program Files (x86)\Anvsoft\Any Video Converter'.
    [string]$AvcDir = (Join-Path $env:USERPROFILE 'Documents\transmute-avc-source'),
    # Output folder. It is replaced on every run.
    [string]$OutDir = (Join-Path (Split-Path $PSScriptRoot -Parent) 'dist\transmute'),
    # Reuse the existing release build instead of running cargo.
    [switch]$SkipBuild
)

$ErrorActionPreference = 'Stop'
$repo = Split-Path $PSScriptRoot -Parent

function Find-Tool([string]$dir, [string]$name) {
    foreach ($d in @($dir, (Join-Path $dir 'bin'))) {
        $p = Join-Path $d $name
        if (Test-Path $p -PathType Leaf) { return $p }
    }
    return $null
}

# 1. Build -------------------------------------------------------------------
if (-not $SkipBuild) {
    Write-Host 'Building release binaries...' -ForegroundColor Cyan
    cargo build --release --manifest-path (Join-Path $repo 'Cargo.toml')
    if ($LASTEXITCODE -ne 0) { throw 'cargo build failed' }
}
$release = Join-Path $repo 'target\release'
foreach ($exe in 'transmute.exe', 'transmute_gui.exe') {
    if (-not (Test-Path (Join-Path $release $exe))) { throw "$exe not found in $release (build first or drop -SkipBuild)" }
}

# 2. Check required inputs before touching the output folder -------------------
$ffmpeg = Find-Tool $FfmpegDir 'ffmpeg.exe'
$ffprobe = Find-Tool $FfmpegDir 'ffprobe.exe'
if (-not $ffmpeg -or -not $ffprobe) { throw "ffmpeg.exe and ffprobe.exe are required in $FfmpegDir (or its bin folder)" }
$profiles = Join-Path $AvcDir 'data\profiles.xml'
if (-not (Test-Path $profiles)) { throw "profiles.xml not found at $profiles (use -AvcDir)" }

# 3. Assemble ----------------------------------------------------------------
# A running copy locks its .exe, so the old folder could only be half-deleted.
# Stop before touching anything.
if (Test-Path $OutDir) {
    $full = (Resolve-Path $OutDir).Path
    $running = Get-Process transmute, transmute_gui, ffmpeg, ffprobe -ErrorAction SilentlyContinue |
        Where-Object { $_.Path -and $_.Path.StartsWith($full, [StringComparison]::OrdinalIgnoreCase) }
    if ($running) {
        throw "Close the running program(s) from $full first: $(($running | ForEach-Object { "$($_.ProcessName) (PID $($_.Id))" }) -join ', ')"
    }
    Remove-Item $OutDir -Recurse -Force
}
$data = New-Item -ItemType Directory -Force (Join-Path $OutDir 'data')
$tools = New-Item -ItemType Directory -Force (Join-Path $OutDir 'tools')

Copy-Item (Join-Path $release 'transmute.exe'), (Join-Path $release 'transmute_gui.exe') $OutDir
Copy-Item $profiles $data
# Your profile defaults (also built into the exes); editable here without rebuilding.
Copy-Item (Join-Path $repo 'config\profile_defaults.ini') $data
Write-Host "Copying FFmpeg from $(Split-Path $ffmpeg) ..." -ForegroundColor Cyan
Copy-Item $ffmpeg, $ffprobe $tools

# Optional tools: missing ones only disable a feature.
$mac = Join-Path $AvcDir 'gnu\mac.exe'
if (Test-Path $mac) { Copy-Item $mac $tools } else { Write-Warning "mac.exe not found: the APE profile will not work" }

$ytCandidates = @(
    (Join-Path $env:APPDATA 'Anvsoft\Common\yt-dlp.exe'),   # AVC keeps this one updated
    (Join-Path $AvcDir 'gnu\yt-dlp.exe')
)
$yt = $ytCandidates | Where-Object { Test-Path $_ } | Select-Object -First 1
if ($yt) { Copy-Item $yt $tools } else { Write-Warning "yt-dlp.exe not found: Add URL / download will not work" }

# 4. Verify with the packaged CLI ------------------------------------------------
Write-Host "`nPackaged into $OutDir" -ForegroundColor Green
& (Join-Path $OutDir 'transmute.exe') info
$size = (Get-ChildItem $OutDir -Recurse -File | Measure-Object Length -Sum).Sum / 1MB
Write-Host ("Total size: {0:N0} MB" -f $size)
