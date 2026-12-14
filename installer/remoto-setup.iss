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
; Disable Windows Restart Manager so it never blocks on the SYSTEM service or --tray helper.
; We cleanly stop the service and terminate all RemotoControl.exe processes ourselves below.
CloseApplications=no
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
; Interactive install: offer launch checkbox on finish page (as logged-in desktop user).
Filename: "{app}\RemotoControl.exe"; Description: "{cm:LaunchProgram,RemotoControl}"; Flags: nowait postinstall runasoriginaluser skipifsilent
; Silent hot-update (/VERYSILENT): automatically relaunch updated client as logged-in desktop user.
Filename: "{app}\RemotoControl.exe"; Flags: nowait runasoriginaluser skipifnotsilent

[UninstallRun]
Filename: "{app}\RemotoControl.exe"; Parameters: "--uninstall-service"; RunOnceId: "UninstallService"; Flags: runhidden waituntilterminated

[Code]
procedure StopAllRemotoProcesses;
var
  ResultCode: Integer;
  I: Integer;
begin
  // Stop service first so it does not respawn --tray or helper processes.
  Exec('sc.exe', 'stop RemotoControl', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  Exec('net.exe', 'stop RemotoControl /y', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  // Terminate all RemotoControl.exe instances (main UI, --tray, --cm, --server).
  for I := 1 to 3 do begin
    Exec('taskkill.exe', '/F /IM RemotoControl.exe /T', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
    Sleep(350);
  end;
  Sleep(500);
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  Result := '';
  StopAllRemotoProcesses;
end;
