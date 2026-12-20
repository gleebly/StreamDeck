<#
.SYNOPSIS
    Native Windows x64 build & portable bundle script for StreamDeck (Client + Host).
.DESCRIPTION
    Builds streamdeck-client.exe and streamdeck-host.exe natively on Windows using MSVC,
    assuming Rust MSVC toolchain, GStreamer MSVC x64 (Runtime + Devel), and SDL2 VC dev are installed.
.EXAMPLE
    .\scripts\build-windows.ps1 -GstRoot "C:\gstreamer\1.0\msvc_x86_64" -Sdl2Root "C:\SDL2-2.32.4"
#>
param(
    [string]$GstRoot = $env:GSTREAMER_1_0_ROOT_MSVC_X86_64,
    [string]$Sdl2Root = $env:SDL2_DIR
)

$ErrorActionPreference = "Stop"
$RepoRoot = Split-Path -Parent $PSScriptRoot

if (-not $GstRoot -or -not (Test-Path $GstRoot)) {
    $GstRoot = "C:\Program Files\gstreamer\1.0\msvc_x86_64"
}
if (-not (Test-Path $GstRoot)) {
    throw "GStreamer MSVC x64 not found. Install GStreamer MSVC x86_64 Runtime + Development installers from https://gstreamer.freedesktop.org/download/ and pass -GstRoot."
}

$env:PATH = "$GstRoot\bin;$env:PATH"
$env:PKG_CONFIG_PATH = "$GstRoot\lib\pkgconfig"
if ($Sdl2Root -and (Test-Path "$Sdl2Root\lib\x64")) {
    $env:LIB = "$Sdl2Root\lib\x64;$env:LIB"
}

Push-Location $RepoRoot
try {
    Write-Host "Building StreamDeck Windows x64 release binaries..." -ForegroundColor Cyan
    cargo build --release --workspace
    if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }

    $OutDir = Join-Path $RepoRoot "dist\streamdeck-windows-x64"
    New-Item -ItemType Directory -Force -Path $OutDir, "$OutDir\gst-plugins" | Out-Null

    Copy-Item "target\release\streamdeck-client.exe" $OutDir -Force
    Copy-Item "target\release\streamdeck-host.exe" $OutDir -Force
    if ($Sdl2Root -and (Test-Path "$Sdl2Root\lib\x64\SDL2.dll")) {
        Copy-Item "$Sdl2Root\lib\x64\SDL2.dll" $OutDir -Force
    }
    Write-Host "Built successfully into $OutDir" -ForegroundColor Green
} finally {
    Pop-Location
}
