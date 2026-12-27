<#
.SYNOPSIS
    Standalone Windows installer and uninstaller for StreamDeck (Windows Beta).
.DESCRIPTION
    Installs streamdeck-desktop.exe, streamdeck.ico, and any companion/host/client
    runtime files present in -SourceDir into -InstallDir, creates Start Menu and
    optional Desktop shortcuts, registers Add/Remove Programs, checks WebView2
    Runtime availability, and optionally configures Host autostart and Firewall rules.
.EXAMPLE
    .\install-windows.ps1
    .\install-windows.ps1 -Autostart -Firewall
    .\install-windows.ps1 -Uninstall -PurgeConfig
#>
[CmdletBinding()]
param(
    [string]$InstallDir = (Join-Path $env:LOCALAPPDATA "Programs\StreamDeck"),
    [string]$SourceDir = $PSScriptRoot,
    [switch]$Uninstall,
    [switch]$NoDesktopShortcut,
    [switch]$Autostart,
    [switch]$Firewall,
    [switch]$Silent,
    [switch]$PurgeConfig
)

$ErrorActionPreference = "Stop"

$AppVersion = "0.1.0-beta"
$UninstallRegPath = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\StreamDeck"
$RunRegPath = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Run"
$RunValueName = "StreamDeckHost"
$StartMenuDir = Join-Path (Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs") "StreamDeck"
$DesktopShortcutPath = Join-Path ([Environment]::GetFolderPath("Desktop")) "StreamDeck.lnk"

function Write-Info {
    param([string]$Message)
    if (-not $Silent) {
        Write-Host $Message -ForegroundColor Cyan
    }
}

function Stop-StreamDeckProcesses {
    foreach ($procName in @("streamdeck-desktop", "streamdeck-host", "streamdeck-client")) {
        $procs = Get-Process -Name $procName -ErrorAction SilentlyContinue
        if ($procs) {
            Write-Info "Stopping running $procName..."
            $procs | Stop-Process -Force -ErrorAction SilentlyContinue
            Start-Sleep -Milliseconds 300
        }
    }
}

function Test-WebView2Installed {
    $guid = "{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}"
    $keys = @(
        "HKLM:\SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\$guid",
        "HKLM:\SOFTWARE\Microsoft\EdgeUpdate\Clients\$guid",
        "HKCU:\Software\Microsoft\EdgeUpdate\Clients\$guid"
    )
    foreach ($k in $keys) {
        if (Test-Path $k) {
            $pv = (Get-ItemProperty -Path $k -Name "pv" -ErrorAction SilentlyContinue).pv
            if (-not [string]::IsNullOrWhiteSpace($pv)) {
                return $true
            }
        }
    }
    return $false
}

function New-ShortcutFile {
    param(
        [string]$ShortcutPath,
        [string]$TargetPath,
        [string]$Arguments = "",
        [string]$WorkingDirectory = "",
        [string]$IconLocation = "",
        [string]$Description = ""
    )
    $parentDir = Split-Path -Parent $ShortcutPath
    if (-not (Test-Path $parentDir)) {
        New-Item -ItemType Directory -Force -Path $parentDir | Out-Null
    }
    $shell = New-Object -ComObject WScript.Shell
    try {
        $shortcut = $shell.CreateShortcut($ShortcutPath)
        $shortcut.TargetPath = $TargetPath
        if ($Arguments) { $shortcut.Arguments = $Arguments }
        if ($WorkingDirectory) { $shortcut.WorkingDirectory = $WorkingDirectory }
        if ($IconLocation) { $shortcut.IconLocation = $IconLocation }
        if ($Description) { $shortcut.Description = $Description }
        $shortcut.Save()
    } finally {
        [void][System.Runtime.InteropServices.Marshal]::ReleaseComObject($shell)
    }
}

function Invoke-Uninstall {
    Write-Info "Uninstalling StreamDeck from $InstallDir..."
    Stop-StreamDeckProcesses

    if (Test-Path $StartMenuDir) {
        Remove-Item -LiteralPath $StartMenuDir -Recurse -Force -ErrorAction SilentlyContinue
    }
    if (Test-Path $DesktopShortcutPath) {
        Remove-Item -LiteralPath $DesktopShortcutPath -Force -ErrorAction SilentlyContinue
    }

    if (Test-Path $RunRegPath) {
        if (Get-ItemProperty -Path $RunRegPath -Name $RunValueName -ErrorAction SilentlyContinue) {
            Remove-ItemProperty -Path $RunRegPath -Name $RunValueName -Force -ErrorAction SilentlyContinue
        }
    }
    if (Test-Path $UninstallRegPath) {
        Remove-Item -Path $UninstallRegPath -Recurse -Force -ErrorAction SilentlyContinue
    }

    if (Test-Path $InstallDir) {
        try {
            Remove-Item -LiteralPath $InstallDir -Recurse -Force
        } catch {
            Write-Warning "Some files in '$InstallDir' could not be deleted immediately: $_"
        }
    }

    if ($PurgeConfig) {
        foreach ($cfgDir in @(
            (Join-Path $env:APPDATA "streamdeck"),
            (Join-Path $env:LOCALAPPDATA "streamdeck")
        )) {
            if (Test-Path $cfgDir) {
                Write-Info "Removing configuration directory: $cfgDir"
                Remove-Item -LiteralPath $cfgDir -Recurse -Force -ErrorAction SilentlyContinue
            }
        }
    }

    if (-not $Silent) {
        Write-Host "StreamDeck has been uninstalled." -ForegroundColor Green
    }
}

if ($Uninstall) {
    Invoke-Uninstall
    return
}

$ResolvedSource = (Resolve-Path -LiteralPath $SourceDir).Path
$CompanionSrc = Join-Path $ResolvedSource "streamdeck-desktop.exe"
if (-not (Test-Path -LiteralPath $CompanionSrc)) {
    throw "Required binary 'streamdeck-desktop.exe' not found in SourceDir '$ResolvedSource'."
}

$IconSrc = Join-Path $ResolvedSource "streamdeck.ico"
if (-not (Test-Path -LiteralPath $IconSrc)) {
    $RepoIconFallback = Join-Path (Split-Path -Parent $PSScriptRoot) (Join-Path "assets" "streamdeck.ico")
    if (Test-Path -LiteralPath $RepoIconFallback) {
        $IconSrc = $RepoIconFallback
    }
}

Stop-StreamDeckProcesses

Write-Info "Installing StreamDeck ($AppVersion) into $InstallDir..."
New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null

# Core files
Copy-Item -LiteralPath $CompanionSrc -Destination (Join-Path $InstallDir "streamdeck-desktop.exe") -Force
if (Test-Path -LiteralPath $IconSrc) {
    Copy-Item -LiteralPath $IconSrc -Destination (Join-Path $InstallDir "streamdeck.ico") -Force
}

# Optional host/client binaries & runtime libraries
foreach ($optExe in @("streamdeck-host.exe", "streamdeck-client.exe")) {
    $srcPath = Join-Path $ResolvedSource $optExe
    if (Test-Path -LiteralPath $srcPath) {
        Copy-Item -LiteralPath $srcPath -Destination (Join-Path $InstallDir $optExe) -Force
    }
}

Get-ChildItem -LiteralPath $ResolvedSource -Filter "*.dll" -File -ErrorAction SilentlyContinue | ForEach-Object {
    Copy-Item -LiteralPath $_.FullName -Destination (Join-Path $InstallDir $_.Name) -Force
}

$GstPluginsSrc = Join-Path $ResolvedSource "gst-plugins"
if (Test-Path -LiteralPath $GstPluginsSrc) {
    $GstPluginsDst = Join-Path $InstallDir "gst-plugins"
    New-Item -ItemType Directory -Force -Path $GstPluginsDst | Out-Null
    Copy-Item -Path (Join-Path $GstPluginsSrc "*") -Destination $GstPluginsDst -Recurse -Force
}

foreach ($pattern in @("Start-StreamDeck-*.bat", "README-WINDOWS*.txt")) {
    Get-ChildItem -LiteralPath $ResolvedSource -Filter $pattern -File -ErrorAction SilentlyContinue | ForEach-Object {
        Copy-Item -LiteralPath $_.FullName -Destination (Join-Path $InstallDir $_.Name) -Force
    }
}

# Persist installer script inside InstallDir so Add/Remove Programs uninstall works standalone
$InstalledScriptPath = Join-Path $InstallDir "install-windows.ps1"
if ($PSCommandPath -and ($PSCommandPath -ne $InstalledScriptPath)) {
    Copy-Item -LiteralPath $PSCommandPath -Destination $InstalledScriptPath -Force
}

$InstalledCompanion = Join-Path $InstallDir "streamdeck-desktop.exe"
$InstalledHost = Join-Path $InstallDir "streamdeck-host.exe"
$InstalledClient = Join-Path $InstallDir "streamdeck-client.exe"
$InstalledIcon = Join-Path $InstallDir "streamdeck.ico"
$IconLoc = if (Test-Path -LiteralPath $InstalledIcon) { "$InstalledIcon,0" } else { "$InstalledCompanion,0" }

# Start Menu shortcuts
New-Item -ItemType Directory -Force -Path $StartMenuDir | Out-Null
New-ShortcutFile `
    -ShortcutPath (Join-Path $StartMenuDir "StreamDeck.lnk") `
    -TargetPath $InstalledCompanion `
    -WorkingDirectory $InstallDir `
    -IconLocation $IconLoc `
    -Description "StreamDeck Companion App"

if (Test-Path -LiteralPath $InstalledClient) {
    New-ShortcutFile `
        -ShortcutPath (Join-Path $StartMenuDir "StreamDeck Client.lnk") `
        -TargetPath $InstalledClient `
        -WorkingDirectory $InstallDir `
        -IconLocation $IconLoc `
        -Description "StreamDeck Game Streaming Client"
}

$UninstallArgs = "-NoProfile -ExecutionPolicy Bypass -File `"$InstalledScriptPath`" -InstallDir `"$InstallDir`" -Uninstall"
New-ShortcutFile `
    -ShortcutPath (Join-Path $StartMenuDir "Uninstall StreamDeck.lnk") `
    -TargetPath "powershell.exe" `
    -Arguments $UninstallArgs `
    -WorkingDirectory $InstallDir `
    -IconLocation $IconLoc `
    -Description "Uninstall StreamDeck"

if (-not $NoDesktopShortcut) {
    New-ShortcutFile `
        -ShortcutPath $DesktopShortcutPath `
        -TargetPath $InstalledCompanion `
        -WorkingDirectory $InstallDir `
        -IconLocation $IconLoc `
        -Description "StreamDeck Companion App"
}

# Register in Add/Remove Programs (HKCU)
New-Item -Path $UninstallRegPath -Force | Out-Null
Set-ItemProperty -Path $UninstallRegPath -Name "DisplayName" -Value "StreamDeck (Windows Beta)"
Set-ItemProperty -Path $UninstallRegPath -Name "DisplayVersion" -Value $AppVersion
Set-ItemProperty -Path $UninstallRegPath -Name "Publisher" -Value "gleebly"
Set-ItemProperty -Path $UninstallRegPath -Name "URLInfoAbout" -Value "https://gleebly.github.io/StreamDeck/"
Set-ItemProperty -Path $UninstallRegPath -Name "DisplayIcon" -Value $InstalledCompanion
Set-ItemProperty -Path $UninstallRegPath -Name "InstallLocation" -Value $InstallDir
Set-ItemProperty -Path $UninstallRegPath -Name "UninstallString" -Value "powershell.exe $UninstallArgs"
Set-ItemProperty -Path $UninstallRegPath -Name "NoModify" -Type DWord -Value 1
Set-ItemProperty -Path $UninstallRegPath -Name "NoRepair" -Type DWord -Value 1

# Optional Host autostart
if ($Autostart) {
    if (Test-Path -LiteralPath $InstalledHost) {
        if (-not (Test-Path $RunRegPath)) {
            New-Item -Path $RunRegPath -Force | Out-Null
        }
        Set-ItemProperty -Path $RunRegPath -Name $RunValueName -Value "`"$InstalledHost`""
        Write-Info "Configured StreamDeck Host to start on Windows sign-in."
    } else {
        Write-Warning "-Autostart requested, but streamdeck-host.exe is not included in '$ResolvedSource'."
    }
}

# Optional Windows Defender Firewall rules
if ($Firewall) {
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = New-Object Security.Principal.WindowsPrincipal($identity)
    $isAdmin = $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)

    if ($isAdmin) {
        Write-Info "Configuring Windows Defender Firewall rules (UDP 47998, TCP 47990, UDP 47991-47995)..."
        $rules = @(
            @{ Name = "StreamDeck Native (UDP 47998)"; Protocol = "UDP"; LocalPort = "47998" },
            @{ Name = "StreamDeck Web (TCP 47990)"; Protocol = "TCP"; LocalPort = "47990" },
            @{ Name = "StreamDeck WebRTC (UDP 47991-47995)"; Protocol = "UDP"; LocalPort = "47991-47995" }
        )
        foreach ($r in $rules) {
            Get-NetFirewallRule -DisplayName $r.Name -ErrorAction SilentlyContinue | Remove-NetFirewallRule -ErrorAction SilentlyContinue
            New-NetFirewallRule -DisplayName $r.Name -Direction Inbound -Action Allow -Protocol $r.Protocol -LocalPort $r.LocalPort -Profile Any | Out-Null
        }
    } else {
        Write-Warning "-Firewall requires an elevated (Administrator) PowerShell session. Run the following as Administrator to add the rules:"
        Write-Warning "  New-NetFirewallRule -DisplayName 'StreamDeck Native (UDP 47998)' -Direction Inbound -Action Allow -Protocol UDP -LocalPort 47998 -Profile Any"
        Write-Warning "  New-NetFirewallRule -DisplayName 'StreamDeck Web (TCP 47990)' -Direction Inbound -Action Allow -Protocol TCP -LocalPort 47990 -Profile Any"
        Write-Warning "  New-NetFirewallRule -DisplayName 'StreamDeck WebRTC (UDP 47991-47995)' -Direction Inbound -Action Allow -Protocol UDP -LocalPort 47991-47995 -Profile Any"
    }
}

# Check Microsoft Edge WebView2 Runtime
if (-not (Test-WebView2Installed)) {
    Write-Warning "Microsoft Edge WebView2 Runtime was not detected."
    Write-Warning "StreamDeck Companion (streamdeck-desktop.exe) requires WebView2 Runtime:"
    Write-Warning "  https://go.microsoft.com/fwlink/p/?LinkId=2124703"
}

if (-not $Silent) {
    Write-Host "Installed StreamDeck successfully into $InstallDir" -ForegroundColor Green
}
