<#
.SYNOPSIS
    Native Windows x64 build, portable bundle & Inno Setup installer script for StreamDeck.
.DESCRIPTION
    Builds streamdeck-client.exe, streamdeck-host.exe, and streamdeck-desktop.exe natively
    on Windows using MSVC, assuming Rust MSVC toolchain, GStreamer MSVC x64 (Runtime + Devel),
    and SDL2 VC dev are installed. Optionally compiles the full, Host, and Client Inno Setup installers when
    -BuildInstaller is passed.
.EXAMPLE
    .\scripts\build-windows.ps1 -GstRoot "C:\gstreamer\1.0\msvc_x86_64" -Sdl2Root "C:\SDL2-2.32.4"
    .\scripts\build-windows.ps1 -GstRoot "C:\gstreamer\1.0\msvc_x86_64" -Sdl2Root "C:\SDL2-2.32.4" -BuildInstaller
#>
param(
    [string]$GstRoot = $env:GSTREAMER_1_0_ROOT_MSVC_X86_64,
    [string]$Sdl2Root = $env:SDL2_DIR,
    [string]$AppVersion = "0.1.0-beta",
    [switch]$BuildInstaller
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

function Get-PeImports {
    param([string]$FilePath)
    $bytes = [System.IO.File]::ReadAllBytes($FilePath)
    if ($bytes.Length -lt 64 -or $bytes[0] -ne 0x4D -or $bytes[1] -ne 0x5A) { return @() }
    $peOff = [BitConverter]::ToUInt32($bytes, 0x3C)
    if ($peOff + 24 -gt $bytes.Length) { return @() }
    if ($bytes[$peOff] -ne 0x50 -or $bytes[$peOff + 1] -ne 0x45) { return @() }

    $numSec = [BitConverter]::ToUInt16($bytes, $peOff + 6)
    $optSz = [BitConverter]::ToUInt16($bytes, $peOff + 20)
    $optOff = $peOff + 24
    $magic = [BitConverter]::ToUInt16($bytes, $optOff)
    $ddOff = $optOff + $(if ($magic -eq 0x20B) { 112 } else { 96 })
    $impRva = [BitConverter]::ToUInt32($bytes, $ddOff + 8)
    if ($impRva -eq 0) { return @() }

    $secOff = $optOff + $optSz
    $secs = New-Object System.Collections.Generic.List[object]
    for ($i = 0; $i -lt $numSec; $i++) {
        $s = $secOff + ($i * 40)
        $vsize = [BitConverter]::ToUInt32($bytes, $s + 8)
        $vaddr = [BitConverter]::ToUInt32($bytes, $s + 12)
        $rsize = [BitConverter]::ToUInt32($bytes, $s + 16)
        $rptr = [BitConverter]::ToUInt32($bytes, $s + 20)
        $secs.Add([PSCustomObject]@{ VA = $vaddr; Sz = [Math]::Max($vsize, $rsize); RP = $rptr })
    }

    $rvaToOff = {
        param([uint32]$Rva)
        foreach ($sec in $secs) {
            if ($Rva -ge $sec.VA -and $Rva -lt ($sec.VA + $sec.Sz)) {
                return [int]($sec.RP + ($Rva - $sec.VA))
            }
        }
        return -1
    }

    $off = & $rvaToOff $impRva
    if ($off -lt 0) { return @() }

    $dlls = New-Object System.Collections.Generic.List[string]
    while ($off + 20 -le $bytes.Length) {
        $ilt = [BitConverter]::ToUInt32($bytes, $off)
        $nameRva = [BitConverter]::ToUInt32($bytes, $off + 12)
        $off += 20
        if ($nameRva -eq 0 -and $ilt -eq 0) { break }
        $noff = & $rvaToOff $nameRva
        if ($noff -ge 0) {
            $end = $noff
            while ($end -lt $bytes.Length -and $bytes[$end] -ne 0) { $end++ }
            $dlls.Add([System.Text.Encoding]::ASCII.GetString($bytes, $noff, $end - $noff))
        }
    }
    return $dlls
}

function Stage-StreamDeckBundle {
    param(
        [string]$BundleDir,
        [string[]]$Executables,
        [string[]]$Plugins,
        [ValidateSet("full", "host", "client")]
        [string]$Mode
    )

    $IncludeHost = $Mode -ne "client"
    $IncludeClient = $Mode -ne "host"
    $PluginsOutDir = Join-Path $BundleDir "gst-plugins"
    if (Test-Path $BundleDir) { Remove-Item -LiteralPath $BundleDir -Recurse -Force }
    New-Item -ItemType Directory -Force -Path $BundleDir, $PluginsOutDir | Out-Null

    foreach ($Executable in $Executables) {
        Copy-Item "target\release\$Executable" $BundleDir -Force
    }
    Copy-Item "assets\streamdeck.ico" $BundleDir -Force
    if ($IncludeHost) {
        Copy-Item "scripts\install-windows.ps1" $BundleDir -Force
    }

    if ($IncludeClient -and $Sdl2Root -and (Test-Path "$Sdl2Root\lib\x64\SDL2.dll")) {
        Copy-Item "$Sdl2Root\lib\x64\SDL2.dll" $BundleDir -Force
    }

    $GstBin = Join-Path $GstRoot "bin"
    $GstPluginsSrc = Join-Path $GstRoot "lib\gstreamer-1.0"
    $OpusDll = Join-Path $GstBin "opus-0.dll"
    if (Test-Path $OpusDll) {
        Copy-Item $OpusDll $BundleDir -Force
    }

    foreach ($p in $Plugins) {
        $pluginPath = Join-Path $GstPluginsSrc $p
        if (Test-Path $pluginPath) {
            Copy-Item $pluginPath $PluginsOutDir -Force
        } else {
            Write-Warning "GStreamer plugin not found: $p"
        }
    }

    # Resolve transitive GStreamer/GLib DLLs into $BundleDir
    $GstDllMap = @{}
    if (Test-Path $GstBin) {
        Get-ChildItem -LiteralPath $GstBin -Filter "*.dll" -File | ForEach-Object {
            $GstDllMap[$_.Name.ToLowerInvariant()] = $_.FullName
        }
    }

    $Queue = New-Object System.Collections.Generic.Queue[string]
    $Seen = New-Object System.Collections.Generic.HashSet[string]
    Get-ChildItem -LiteralPath $BundleDir -Recurse -File | Where-Object {
        $_.Extension -in @(".exe", ".dll")
    } | ForEach-Object {
        $Queue.Enqueue($_.FullName)
        [void]$Seen.Add($_.Name.ToLowerInvariant())
    }

    $CopiedDlls = 0
    while ($Queue.Count -gt 0) {
        $cur = $Queue.Dequeue()
        foreach ($imp in (Get-PeImports -FilePath $cur)) {
            $low = $imp.ToLowerInvariant()
            if ($Seen.Contains($low)) { continue }
            if ($GstDllMap.ContainsKey($low)) {
                $src = $GstDllMap[$low]
                $dst = Join-Path $BundleDir ([System.IO.Path]::GetFileName($src))
                Copy-Item -LiteralPath $src -Destination $dst -Force
                [void]$Seen.Add($low)
                $Queue.Enqueue($dst)
                $CopiedDlls++
            }
        }
    }
    Write-Host "Copied $CopiedDlls transitive GStreamer/GLib DLLs into $BundleDir." -ForegroundColor Cyan

    if ($IncludeClient) {
        @'
@echo off
setlocal
set "APP_DIR=%~dp0"
set "PATH=%APP_DIR%;%PATH%"
set "GST_PLUGIN_SYSTEM_PATH="
set "GST_PLUGIN_PATH=%APP_DIR%gst-plugins"
set "GST_REGISTRY_1_0=%APP_DIR%gst-registry.bin"
set "RUST_LOG=info"

"%APP_DIR%streamdeck-client.exe" --fullscreen
if errorlevel 1 pause
'@ | Set-Content -Path (Join-Path $BundleDir "Start-StreamDeck-Client.bat") -Encoding Ascii

        @'
@echo off
setlocal
set "APP_DIR=%~dp0"
set "PATH=%APP_DIR%;%PATH%"
set "GST_PLUGIN_SYSTEM_PATH="
set "GST_PLUGIN_PATH=%APP_DIR%gst-plugins"
set "GST_REGISTRY_1_0=%APP_DIR%gst-registry.bin"
set "RUST_LOG=info"

"%APP_DIR%streamdeck-client.exe"
if errorlevel 1 pause
'@ | Set-Content -Path (Join-Path $BundleDir "Start-StreamDeck-Client-Windowed.bat") -Encoding Ascii
    }

    if ($IncludeHost) {
        @'
@echo off
setlocal
set "APP_DIR=%~dp0"
set "PATH=%APP_DIR%;%PATH%"
set "GST_PLUGIN_SYSTEM_PATH="
set "GST_PLUGIN_PATH=%APP_DIR%gst-plugins"
set "GST_REGISTRY_1_0=%APP_DIR%gst-registry-host.bin"
set "RUST_LOG=info"

echo Starting StreamDeck Windows Host (DXGI + WASAPI2 + Steam Launcher)...
"%APP_DIR%streamdeck-host.exe"
pause
'@ | Set-Content -Path (Join-Path $BundleDir "Start-StreamDeck-Host.bat") -Encoding Ascii
    }

    if ($Mode -eq "full") {
        @'
StreamDeck -- Windows x64 Beta (Companion + Client + Host)
==========================================================

Install shortcuts, Add/Remove Programs entry, optional Host autostart, and firewall rules:
  powershell -ExecutionPolicy Bypass -File .\install-windows.ps1

Or run portable binaries directly:
  - streamdeck-desktop.exe          : StreamDeck Companion App (requires WebView2 Runtime)
  - Start-StreamDeck-Client.bat     : StreamDeck Client (Fullscreen)
  - Start-StreamDeck-Host.bat       : StreamDeck Windows Host (DXGI + WASAPI2)
'@ | Set-Content -Path (Join-Path $BundleDir "README-WINDOWS.txt") -Encoding Ascii
    } elseif ($Mode -eq "host") {
        @'
StreamDeck Host -- Windows x64 Beta

Open streamdeck-desktop.exe for the Companion App (requires WebView2 Runtime),
or run Start-StreamDeck-Host.bat to start hosting directly.

To install shortcuts and configure optional Host autostart and firewall rules:
  powershell -ExecutionPolicy Bypass -File .\install-windows.ps1
'@ | Set-Content -Path (Join-Path $BundleDir "README-WINDOWS-HOST.txt") -Encoding Ascii
    } else {
        @'
StreamDeck Client -- Windows x64 Beta

Run Start-StreamDeck-Client.bat for fullscreen mode
or Start-StreamDeck-Client-Windowed.bat for windowed mode.
'@ | Set-Content -Path (Join-Path $BundleDir "README-WINDOWS-CLIENT.txt") -Encoding Ascii
    }
}

Push-Location $RepoRoot
try {
    Write-Host "Building StreamDeck Windows x64 release binaries..." -ForegroundColor Cyan
    cargo build --locked --release --workspace
    if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }

    $DistDir = Join-Path $RepoRoot "dist"
    $OutDir = Join-Path $DistDir "streamdeck-windows-x64"
    $HostOutDir = Join-Path $DistDir "streamdeck-windows-host-x64"
    $ClientOutDir = Join-Path $DistDir "streamdeck-windows-client-x64"

    $Plugins = @(
        "gstcoreelements.dll",
        "gstapp.dll",
        "gstvideoparsersbad.dll",
        "gstvideoconvertscale.dll",
        "gstvideorate.dll",
        "gstd3d11.dll",
        "gstamfcodec.dll",
        "gstnvcodec.dll",
        "gstqsv.dll",
        "gstmediafoundation.dll",
        "gstwasapi2.dll",
        "gstaudioconvert.dll",
        "gstaudioresample.dll",
        "gstopus.dll",
        "gstdav1d.dll",
        "gstplayback.dll",
        "gstwinscreencap.dll",
        "gstvideotestsrc.dll",
        "gstaudiotestsrc.dll"
    )
    $HostPlugins = $Plugins | Where-Object { $_ -notin @("gstdav1d.dll", "gstplayback.dll") }
    $ClientPlugins = $Plugins | Where-Object { $_ -ne "gstwinscreencap.dll" }
    $HostExecutables = @("streamdeck-host.exe", "streamdeck-desktop.exe")
    $ClientExecutables = @("streamdeck-client.exe")

    Stage-StreamDeckBundle -BundleDir $OutDir -Executables ($ClientExecutables + $HostExecutables) -Plugins $Plugins -Mode full
    Stage-StreamDeckBundle -BundleDir $HostOutDir -Executables $HostExecutables -Plugins $HostPlugins -Mode host
    Stage-StreamDeckBundle -BundleDir $ClientOutDir -Executables $ClientExecutables -Plugins $ClientPlugins -Mode client

    $ZipPath = Join-Path $DistDir "streamdeck-windows-x64.zip"
    if (Test-Path $ZipPath) { Remove-Item -LiteralPath $ZipPath -Force }
    if (Get-Command 7z -ErrorAction SilentlyContinue) {
        & 7z a -tzip -mx=5 $ZipPath $OutDir | Out-Null
        if ($LASTEXITCODE -ne 0) { throw "7z failed to create $ZipPath" }
    } else {
        Compress-Archive -Path $OutDir -DestinationPath $ZipPath -Force
    }
    Write-Host "Built portable bundle into $OutDir and $ZipPath" -ForegroundColor Green

    if ($BuildInstaller) {
        $IsccCmd = Get-Command ISCC.exe -ErrorAction SilentlyContinue
        $IsccExe = if ($IsccCmd) { $IsccCmd.Source } else { $null }
        foreach ($candidate in @(
            "C:\Program Files (x86)\Inno Setup 6\ISCC.exe",
            "C:\Program Files\Inno Setup 6\ISCC.exe"
        )) {
            if (-not $IsccExe -and (Test-Path $candidate)) {
                $IsccExe = $candidate
            }
        }
        if (-not $IsccExe) {
            throw "Inno Setup 6 (ISCC.exe) not found on PATH or in standard Program Files directories."
        }

        $IssPath = Join-Path $RepoRoot "packaging\windows\StreamDeck-Setup.iss"
        $Installers = @(
            @{ Mode = "host"; SourceDir = $HostOutDir; Filename = "StreamDeck-Host-Setup-x64-beta.exe" },
            @{ Mode = "client"; SourceDir = $ClientOutDir; Filename = "StreamDeck-Client-Setup-x64-beta.exe" },
            @{ Mode = "full"; SourceDir = $OutDir; Filename = "StreamDeck-Setup-x64.exe" }
        )
        foreach ($Installer in $Installers) {
            Write-Host "Compiling $($Installer.Filename) via $IsccExe..." -ForegroundColor Cyan
            & $IsccExe "/DInstallMode=$($Installer.Mode)" "/DSourceDir=$($Installer.SourceDir)" "/DOutputDir=$DistDir" "/DAppVersion=$AppVersion" $IssPath
            if ($LASTEXITCODE -ne 0) {
                throw "ISCC.exe failed for $($Installer.Filename) with exit code $LASTEXITCODE"
            }

            $InstallerExe = Join-Path $DistDir $Installer.Filename
            if (-not (Test-Path -LiteralPath $InstallerExe -PathType Leaf)) {
                throw "Expected installer output not found at $InstallerExe"
            }
            Write-Host "Installer built successfully: $InstallerExe" -ForegroundColor Green
        }
    }
} finally {
    Pop-Location
}
