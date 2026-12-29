; Inno Setup 6 script for StreamDeck (Windows Beta)
; Select full, host, or client with /DInstallMode and pass the matching /DSourceDir.

#ifndef SourceDir
  #define SourceDir "..\..\dist\streamdeck-windows-x64"
#endif
#ifndef AppVersion
  #define AppVersion "0.1.0-beta"
#endif
#ifndef OutputDir
  #define OutputDir "..\..\dist"
#endif

#ifndef InstallMode
  #define InstallMode "full"
#endif

#if CompareText(InstallMode, "host") == 0
  #define HostOnly 1
  #define ClientOnly 0
  #define HostBundled 1
  #define ProductId "{{E1F2A3B4-5C6D-4E7F-8A9B-0C1D2E3F4A5B}"
  #define ProductName "StreamDeck Host"
  #define MainExe "streamdeck-desktop.exe"
  #define OutputName "StreamDeck-Host-Setup-x64-beta"
  #define ProcessFilter "streamdeck-desktop.exe,streamdeck-host.exe"
#elif CompareText(InstallMode, "client") == 0
  #define HostOnly 0
  #define ClientOnly 1
  #define HostBundled 0
  #define ProductId "{{C2D3E4F5-6A7B-4C8D-9E0F-1A2B3C4D5E6F}"
  #define ProductName "StreamDeck Client"
  #define MainExe "streamdeck-client.exe"
  #define OutputName "StreamDeck-Client-Setup-x64-beta"
  #define ProcessFilter "streamdeck-client.exe"
#else
  #define HostOnly 0
  #define ClientOnly 0
  #define HostBundled FileExists(AddBackslash(SourceDir) + "streamdeck-host.exe")
  #define ProductId "{{B7E4F3D2-8A1C-4E9B-9D6A-3F5C1E2B4A89}"
  #define ProductName "StreamDeck"
  #define MainExe "streamdeck-desktop.exe"
  #define OutputName "StreamDeck-Setup-x64"
  #define ProcessFilter "streamdeck-desktop.exe,streamdeck-host.exe,streamdeck-client.exe"
#endif

[Setup]
AppId={#ProductId}
AppName={#ProductName}
AppVersion={#AppVersion}
AppVerName={#ProductName} {#AppVersion} (Windows Beta)
AppPublisher=gleebly
AppPublisherURL=https://gleebly.github.io/StreamDeck/
AppSupportURL=https://github.com/gleebly/StreamDeck
AppUpdatesURL=https://github.com/gleebly/StreamDeck/releases
DefaultDirName={localappdata}\Programs\{#ProductName}
DefaultGroupName={#ProductName}
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
SetupIconFile=..\..\assets\streamdeck.ico
UninstallDisplayIcon={app}\{#MainExe}
UninstallDisplayName={#ProductName} (Windows Beta)
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
OutputDir={#OutputDir}
OutputBaseFilename={#OutputName}
CloseApplications=yes
CloseApplicationsFilter={#ProcessFilter}
RestartApplications=no
ChangesEnvironment=no

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "Create a desktop shortcut"; GroupDescription: "{cm:AdditionalIcons}"
#if HostBundled
Name: "autostart"; Description: "Start StreamDeck Host when I sign in to Windows"; GroupDescription: "Startup & Networking:"
#endif
#if !ClientOnly
Name: "firewall"; Description: "Add Windows Defender Firewall rules (UDP 47998, TCP 47990, UDP 47991-47995)"; GroupDescription: "Startup & Networking:"; Flags: unchecked
#endif

[Files]
Source: "{#SourceDir}\{#MainExe}"; DestDir: "{app}"; Flags: ignoreversion
#if HostOnly || ClientOnly
Source: "{#SourceDir}\streamdeck.ico"; DestDir: "{app}"; Flags: ignoreversion
#else
Source: "..\..\assets\streamdeck.ico"; DestDir: "{app}"; Flags: ignoreversion
#endif

#if HostOnly
Source: "{#SourceDir}\streamdeck-host.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\Start-StreamDeck-Host.bat"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\install-windows.ps1"; DestDir: "{app}"; Flags: ignoreversion
#elif ClientOnly
Source: "{#SourceDir}\Start-StreamDeck-Client*.bat"; DestDir: "{app}"; Flags: ignoreversion
#else
Source: "{#SourceDir}\streamdeck-host.exe"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "{#SourceDir}\streamdeck-client.exe"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "{#SourceDir}\Start-StreamDeck-*.bat"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "{#SourceDir}\install-windows.ps1"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
#endif
Source: "{#SourceDir}\*.dll"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "{#SourceDir}\gst-plugins\*"; DestDir: "{app}\gst-plugins"; Flags: ignoreversion recursesubdirs createallsubdirs skipifsourcedoesntexist
Source: "{#SourceDir}\README-WINDOWS*.txt"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist

[Icons]
#if ClientOnly
Name: "{group}\StreamDeck Client"; Filename: "{app}\streamdeck-client.exe"; Parameters: "--fullscreen"; IconFilename: "{app}\streamdeck.ico"
Name: "{group}\StreamDeck Client (Windowed)"; Filename: "{app}\streamdeck-client.exe"; IconFilename: "{app}\streamdeck.ico"
Name: "{autodesktop}\StreamDeck Client"; Filename: "{app}\streamdeck-client.exe"; Parameters: "--fullscreen"; IconFilename: "{app}\streamdeck.ico"; Tasks: desktopicon
#else
Name: "{group}\{#ProductName}"; Filename: "{app}\streamdeck-desktop.exe"; IconFilename: "{app}\streamdeck.ico"
Name: "{autodesktop}\{#ProductName}"; Filename: "{app}\streamdeck-desktop.exe"; IconFilename: "{app}\streamdeck.ico"; Tasks: desktopicon
#if HostOnly
Name: "{group}\Start StreamDeck Host"; Filename: "{app}\streamdeck-host.exe"; IconFilename: "{app}\streamdeck.ico"
#else
Name: "{group}\StreamDeck Client"; Filename: "{app}\streamdeck-client.exe"; IconFilename: "{app}\streamdeck.ico"; Check: HasInstalledClient
#endif
#endif
Name: "{group}\Uninstall {#ProductName}"; Filename: "{uninstallexe}"; IconFilename: "{app}\streamdeck.ico"

#if HostBundled
[Registry]
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "StreamDeckHost"; ValueData: """{app}\streamdeck-host.exe"""; Tasks: autostart; Check: HasInstalledHost; Flags: uninsdeletevalue
#endif

[Run]
#if ClientOnly
Filename: "{app}\streamdeck-client.exe"; Description: "Launch StreamDeck Client"; Flags: nowait postinstall skipifsilent
#else
Filename: "{app}\streamdeck-desktop.exe"; Description: "Launch StreamDeck Companion"; Flags: nowait postinstall skipifsilent

#endif

[Code]
#if !ClientOnly
const
  WebView2ClientGuid = '{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}';
  WebView2DownloadUrl = 'https://go.microsoft.com/fwlink/p/?LinkId=2124703';
  RunSubkey = 'Software\Microsoft\Windows\CurrentVersion\Run';

#if !HostOnly
function HasInstalledClient: Boolean;
begin
  Result := FileExists(ExpandConstant('{app}\streamdeck-client.exe'));
end;

#endif

#if HostBundled
function HasInstalledHost: Boolean;
begin
  Result := FileExists(ExpandConstant('{app}\streamdeck-host.exe'));
end;

#endif

function HasWebView2InKey(const RootKey: Integer; const Subkey: String): Boolean;
var
  VersionStr: String;
begin
  Result := RegQueryStringValue(RootKey, Subkey, 'pv', VersionStr) and (Trim(VersionStr) <> '');
end;

function IsWebView2Installed: Boolean;
begin
  Result :=
    HasWebView2InKey(HKEY_LOCAL_MACHINE, 'SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\' + WebView2ClientGuid) or
    HasWebView2InKey(HKEY_LOCAL_MACHINE, 'SOFTWARE\Microsoft\EdgeUpdate\Clients\' + WebView2ClientGuid) or
    HasWebView2InKey(HKEY_CURRENT_USER, 'Software\Microsoft\EdgeUpdate\Clients\' + WebView2ClientGuid);
end;

#endif

procedure StopProcessByName(const ImageName: String);
var
  ResultCode: Integer;
begin
  { Try graceful close first, then force-terminate if still active. }
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/IM ' + ImageName + ' /T', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/F /IM ' + ImageName + ' /T', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
end;

procedure StopRunningStreamDeckProcesses;
begin
#if !ClientOnly
  StopProcessByName('streamdeck-desktop.exe');
  StopProcessByName('streamdeck-host.exe');
#endif
#if !HostOnly
  StopProcessByName('streamdeck-client.exe');
#endif
end;

#if !ClientOnly
procedure ConfigureFirewallRules;
var
  CmdArgs: String;
  ResultCode: Integer;
begin
  CmdArgs :=
    '/c ' +
    'netsh advfirewall firewall delete rule name="StreamDeck Native (UDP 47998)" >nul 2>&1 & ' +
    'netsh advfirewall firewall add rule name="StreamDeck Native (UDP 47998)" dir=in action=allow protocol=UDP localport=47998 & ' +
    'netsh advfirewall firewall delete rule name="StreamDeck Web (TCP 47990)" >nul 2>&1 & ' +
    'netsh advfirewall firewall add rule name="StreamDeck Web (TCP 47990)" dir=in action=allow protocol=TCP localport=47990 & ' +
    'netsh advfirewall firewall delete rule name="StreamDeck WebRTC (UDP 47991-47995)" >nul 2>&1 & ' +
    'netsh advfirewall firewall add rule name="StreamDeck WebRTC (UDP 47991-47995)" dir=in action=allow protocol=UDP localport=47991-47995';

  if IsAdminInstallMode then
  begin
    Exec(ExpandConstant('{cmd}'), CmdArgs, '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  end
  else
  begin
    if not ShellExec('runas', ExpandConstant('{cmd}'), CmdArgs, '', SW_HIDE, ewWaitUntilTerminated, ResultCode) then
    begin
      if not WizardSilent then
        MsgBox('Could not elevate to add Windows Defender Firewall rules. You can add UDP 47998, TCP 47990, and UDP 47991-47995 manually in Windows Defender Firewall.', mbInformation, MB_OK);
    end;
  end;
end;

procedure InitializeWizard;
begin
  if (not IsWebView2Installed) and (not WizardSilent) then
  begin
    MsgBox(
      'Microsoft Edge WebView2 Runtime was not detected on this PC.' + #13#10 + #13#10 +
      'StreamDeck Companion (streamdeck-desktop.exe) requires the WebView2 Runtime to display its interface. ' +
      'Installation will continue normally, and you can install WebView2 from:' + #13#10 +
      WebView2DownloadUrl,
      mbInformation,
      MB_OK
    );
  end;
end;

#endif

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  StopRunningStreamDeckProcesses;
  Result := '';
end;

#if !ClientOnly
procedure CurStepChanged(CurStep: TSetupStep);
begin
  if (CurStep = ssPostInstall) and WizardIsTaskSelected('firewall') then
  begin
    ConfigureFirewallRules;
  end;
end;

#endif

function InitializeUninstall: Boolean;
begin
  StopRunningStreamDeckProcesses;
  Result := True;
end;

#if !ClientOnly
procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usPostUninstall then
  begin
    if RegValueExists(HKEY_CURRENT_USER, RunSubkey, 'StreamDeckHost') then
      RegDeleteValue(HKEY_CURRENT_USER, RunSubkey, 'StreamDeckHost');
  end;
end;
#endif
