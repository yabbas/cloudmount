; CloudMount installer (Inno Setup 6.3+ or 7).
; Build with installer\build-installer.ps1, which compiles the Rust code,
; fetches and verifies WinFsp, and passes the version in.

#ifndef AppVersion
  #define AppVersion "0.1.0"
#endif
; Where the release binaries are; build-installer.ps1 passes its own build folder.
#ifndef BinDir
  #define BinDir "..\target\release"
#endif
#define AppName "CloudMount"
#define AppExe "CloudMount.exe"
#define RunKey "Software\Microsoft\Windows\CurrentVersion\Run"
; WinFsp is bundled only if build-installer.ps1 downloaded it.
#define BundleWinFsp FileExists(AddBackslash(SourcePath) + "deps\winfsp.msi")

[Setup]
; Keep this AppId forever: it is how upgrades find the existing install.
AppId={{8F3C2A5E-6B1D-4C9A-9E7F-2D4B6A1C3E59}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
AppPublisher=CloudMount
VersionInfoVersion={#AppVersion}
DefaultDirName={autopf}\{#AppName}
DefaultGroupName={#AppName}
DisableProgramGroupPage=yes
OutputDir=..\dist
OutputBaseFilename=CloudMount-Setup-{#AppVersion}
SetupIconFile=..\assets\cloudmount.ico
UninstallDisplayIcon={app}\{#AppExe}
UninstallDisplayName={#AppName}
LicenseFile=license.txt
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
; Program Files and WinFsp's driver both need administrator rights.
PrivilegesRequired=admin
; Ask a running CloudMount to close before replacing its files.
CloseApplications=yes
RestartApplications=no
; The startup entry is written to the installing user's registry on purpose.
UsedUserAreasWarning=no

[Tasks]
Name: "autostart"; Description: "Start CloudMount when I sign in to Windows"; GroupDescription: "Startup:"
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "{#BinDir}\CloudMount.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#BinDir}\cloudmount-cli.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\README.md"; DestDir: "{app}"; Flags: ignoreversion
#if BundleWinFsp
Source: "deps\winfsp.msi"; DestDir: "{tmp}"; Flags: deleteafterinstall; Check: WinFspMissing
#endif

[Icons]
Name: "{autoprograms}\{#AppName}"; Filename: "{app}\{#AppExe}"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\{#AppExe}"; Tasks: desktopicon

[Registry]
; Same entry the app's own "Start with Windows" switch uses.
Root: HKCU; Subkey: "{#RunKey}"; ValueType: string; ValueName: "{#AppName}"; ValueData: """{app}\{#AppExe}"""; Tasks: autostart
; Always remove it on uninstall, even if it was switched on from the app.
Root: HKCU; Subkey: "{#RunKey}"; ValueType: none; ValueName: "{#AppName}"; Flags: uninsdeletevalue

[Run]
#if BundleWinFsp
Filename: "msiexec.exe"; Parameters: "/i ""{tmp}\winfsp.msi"" /passive /norestart"; StatusMsg: "Installing WinFsp (the file system driver CloudMount uses)..."; Check: WinFspMissing; Flags: waituntilterminated
#endif
; runasoriginaluser: the drive must be mounted by the normal (non-elevated)
; user, otherwise File Explorer cannot see it.
Filename: "{app}\{#AppExe}"; Description: "Start CloudMount now"; Flags: nowait postinstall skipifsilent runasoriginaluser

[UninstallRun]
; Stop the tray app (this also unmounts the drive) before files are removed.
Filename: "{sys}\taskkill.exe"; Parameters: "/IM {#AppExe} /F"; Flags: runhidden; RunOnceId: "StopCloudMount"

[UninstallDelete]
; The settings window's browser cache (settings themselves are kept).
Type: filesandordirs; Name: "{localappdata}\CloudMount\WebView2"

[Code]
// Close a running CloudMount before files are replaced (upgrades). The tray
// app has no ordinary window for Windows' Restart Manager to close.
function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  Code: Integer;
begin
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/IM {#AppExe} /F', '', SW_HIDE, ewWaitUntilTerminated, Code);
  Result := '';
end;

function WinFspMissing: Boolean;
begin
  Result := not (RegKeyExists(HKLM32, 'SOFTWARE\WinFsp') or RegKeyExists(HKLM64, 'SOFTWARE\WinFsp'));
end;

#if !BundleWinFsp
procedure CurStepChanged(CurStep: TSetupStep);
begin
  if (CurStep = ssPostInstall) and WinFspMissing and not WizardSilent then
    MsgBox('CloudMount needs WinFsp to create the drive.' + #13#10#13#10 +
      'CloudMount will show a download link in its Settings window, or get it from https://winfsp.dev/rel/', mbInformation, MB_OK);
end;
#endif
