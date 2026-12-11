; One-click Windows x64 installer for RemotoControl (Pure-UDP)
; Installs to C:\Program Files\RemotoControl (isolated from official RustDesk),
; registers & starts the RemotoControl Windows service automatically (no second
; "Install" step inside the app), and supports /VERYSILENT in-app hot-updates
; with automatic relaunch.

#ifndef AppVersion
  #define AppVersion "3.1.0"
#endif
#ifndef SourceDir
  #define SourceDir "..\rustdesk\flutter\build\windows\x64\runner\Release"
#endif
#ifndef OutputDir
  #define OutputDir "..\release-out"
#endif
#ifndef OutputBaseFilename
  #define OutputBaseFilename "RemotoControl-v3.1.0-win64"
#endif

[Setup]
AppId={{8E9F4A12-3C7D-4B5E-9A11-7F8D6C5B4A32}
AppName=RemotoControl
AppVersion={#AppVersion}
AppPublisher=RemotoControl
DefaultDirName={autopf}\RemotoControl
DefaultGroupName=RemotoControl
DisableProgramGroupPage=yes
OutputDir={#OutputDir}
OutputBaseFilename={#OutputBaseFilename}
Compression=lzma2/max
SolidCompression=yes
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
PrivilegesRequired=admin
WizardStyle=modern
CloseApplications=yes
RestartApplications=no

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"

[Files]
Source: "{#SourceDir}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{group}\RemotoControl"; Filename: "{app}\RemotoControl.exe"
Name: "{autodesktop}\RemotoControl"; Filename: "{app}\RemotoControl.exe"; Tasks: desktopicon

[Run]
; Install & start the background Windows service during setup so no in-app install is ever needed.
Filename: "{app}\RemotoControl.exe"; Parameters: "--install-service"; StatusMsg: "Installing RemotoControl service..."; Flags: runhidden waituntilterminated
; Interactive install: offer launch checkbox on finish page.
Filename: "{app}\RemotoControl.exe"; Description: "{cm:LaunchProgram,RemotoControl}"; Flags: nowait postinstall skipifsilent
; Silent hot-update (/VERYSILENT): automatically relaunch updated client.
Filename: "{app}\RemotoControl.exe"; Flags: nowait skipifnotsilent

[UninstallRun]
Filename: "{app}\RemotoControl.exe"; Parameters: "--uninstall-service"; RunOnceId: "UninstallService"; Flags: runhidden waituntilterminated

[Code]
function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  ResultCode: Integer;
begin
  Result := '';
  // Stop any existing RemotoControl service & processes cleanly before replacing binaries.
  Exec('sc.exe', 'stop RemotoControl', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  Exec('taskkill.exe', '/F /IM RemotoControl.exe /T', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  Sleep(700);
end;
