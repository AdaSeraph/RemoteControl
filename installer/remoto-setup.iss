; One-click Windows x64 installer for RemotoControl (Pure-UDP)
; Installs strictly to C:\Program Files\RemotoControl (isolated from official RustDesk),
; registers & updates the RemotoControl Windows service via native C++ --service-control
; (granting Interactive User start/stop DACL for 0-UAC exit & restart), and supports
; /VERYSILENT out-of-process hot-updates with zero file-lock conflicts.

#ifndef AppVersion
  #define AppVersion "3.2.1"
#endif
#ifndef SourceDir
  #define SourceDir "..\rustdesk\flutter\build\windows\x64\runner\Release"
#endif
#ifndef OutputDir
  #define OutputDir "..\release-out"
#endif
#ifndef OutputBaseFilename
  #define OutputBaseFilename "RemotoControl-v3.2.1-win64"
#endif

[Setup]
AppId={{8E9F4A12-3C7D-4B5E-9A11-7F8D6C5B4A32}
AppName=RemotoControl
AppVersion={#AppVersion}
AppPublisher=RemotoControl
DefaultDirName={autopf}\RemotoControl
UsePreviousAppDir=no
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
CloseApplications=no
RestartApplications=no

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"

[Dirs]
Name: "{commonappdata}\RemotoControl"; Permissions: users-modify
Name: "{commonappdata}\RemotoControl\staging"; Permissions: users-modify
Name: "{commonappdata}\RemotoControl\trusted_staging"; Permissions: admins-full system-full

[Registry]
Root: HKLM; Subkey: "Software\Microsoft\Windows\CurrentVersion\Uninstall\RemotoControl"; ValueType: string; ValueName: "InstallLocation"; ValueData: "{app}"; Flags: uninsdeletekey

[Files]
Source: "{#SourceDir}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{group}\RemotoControl"; Filename: "{app}\RemotoControl.exe"
Name: "{autodesktop}\RemotoControl"; Filename: "{app}\RemotoControl.exe"; Tasks: desktopicon

[Run]
; Install/update & start the background Windows service cleanly via pure C++ --service-control
; (updates lpBinaryPathName via ChangeServiceConfigW, sets IU start/stop DACL, starts service).
Filename: "{app}\RemotoControl.exe"; Parameters: "--service-control create-service RemotoControl ""{app}\RemotoControl.exe"""; StatusMsg: "Installing RemotoControl service..."; Flags: runhidden waituntilterminated
; Interactive install: offer launch checkbox on finish page (as logged-in desktop user).
Filename: "{app}\RemotoControl.exe"; Description: "{cm:LaunchProgram,RemotoControl}"; Flags: nowait postinstall runasoriginaluser skipifsilent
; Silent install fallback (when NOT invoked by updater_agent with /NO_RELAUNCH): relaunch.
Filename: "{app}\RemotoControl.exe"; Flags: nowait runasoriginaluser skipifnotsilent; Check: ShouldRelaunchAfterSilent

[UninstallRun]
Filename: "{app}\RemotoControl.exe"; Parameters: "--service-control remove RemotoControl"; RunOnceId: "UninstallService"; Flags: runhidden waituntilterminated

[Code]
function ShouldRelaunchAfterSilent: Boolean;
begin
  Result := Pos('/NO_RELAUNCH', UpperCase(GetCmdTail)) = 0;
end;

procedure StopAllRemotoProcesses;
var
  ResultCode: Integer;
  I: Integer;
  AppExe: String;
  LegacyExe: String;
begin
  // Prefer native --service-control stop which polls strictly until SERVICE_STOPPED.
  AppExe := ExpandConstant('{app}\RemotoControl.exe');
  if FileExists(AppExe) then begin
    Exec(AppExe, '--service-control stop RemotoControl', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  end else begin
    Exec('sc.exe', 'stop RemotoControl', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
    Exec('net.exe', 'stop RemotoControl /y', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  end;

  // Terminate all RemotoControl.exe and privacy broker processes cleanly.
  for I := 1 to 4 do begin
    Exec('taskkill.exe', '/F /IM RemotoControl.exe /T', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
    Exec('taskkill.exe', '/F /IM RuntimeBroker_remoto.exe /T', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
    Exec('taskkill.exe', '/F /IM RuntimeBroker_rustdesk.exe /T', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
    Sleep(300);
  end;
  Sleep(400);

  // Clean up legacy v3.1.x / v3.2.0 RemotoControl.exe accidentally placed inside {autopf}\RustDesk.
  LegacyExe := ExpandConstant('{autopf}\RustDesk\RemotoControl.exe');
  if (CompareText(ExpandConstant('{app}'), ExpandConstant('{autopf}\RustDesk')) <> 0) and FileExists(LegacyExe) then begin
    DeleteFile(LegacyExe);
  end;
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  Result := '';
  StopAllRemotoProcesses;
end;
