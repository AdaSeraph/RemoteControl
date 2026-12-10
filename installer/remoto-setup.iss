; One-click Windows x64 installer for RemotoControl (RustDesk Pure-UDP)
; Stops any existing RustDesk service/process, installs files, registers & starts
; the Windows service automatically (no second "Install" step inside the app),
; and launches the client.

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
DefaultDirName={autopf}\RustDesk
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
Name: "{group}\RemotoControl"; Filename: "{app}\rustdesk.exe"
Name: "{autodesktop}\RemotoControl"; Filename: "{app}\rustdesk.exe"; Tasks: desktopicon

[Run]
; Install & start the background Windows service during initial setup so no
; in-app "Install" step is ever needed.
Filename: "{app}\rustdesk.exe"; Parameters: "--install-service"; StatusMsg: "Installing system service..."; Flags: runhidden waituntilterminated
Filename: "{app}\rustdesk.exe"; Description: "{cm:LaunchProgram,RemotoControl}"; Flags: nowait postinstall skipifsilent

[UninstallRun]
Filename: "{app}\rustdesk.exe"; Parameters: "--uninstall-service"; RunOnceId: "UninstallService"; Flags: runhidden waituntilterminated

[Code]
function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  ResultCode: Integer;
begin
  Result := '';
  // Stop any existing RustDesk service & processes cleanly before replacing binaries.
  Exec('sc.exe', 'stop RustDesk', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  Exec('taskkill.exe', '/F /IM rustdesk.exe /T', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  Sleep(600);
end;
