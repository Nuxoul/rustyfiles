; rustyfiles Windows Installer (Inno Setup 6)
; Supports choosing any installation directory, per-user (no UAC) or all-users install,
; automatic process shutdown, system integration tasks, and full registry cleanup on uninstall.

#define MyAppName "rustyfiles"
#define MyAppVersion "1.0.19"
#define MyAppPublisher "rustyfiles"
#define MyAppExeName "rustyfiles.exe"

[Setup]
AppId={{B4E73C2A-8A1F-4D53-9F92-6F0C5F5F1A42}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppVerName={#MyAppName} {#MyAppVersion}
AppPublisher={#MyAppPublisher}
; Default to LocalAppData\Programs\rustyfiles (cleanly separate from %LOCALAPPDATA%\rustyfiles cache)
DefaultDirName={autopf}\{#MyAppName}
DisableDirPage=no
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
SetupIconFile=..\..\crates\rf-app\assets\rustyfiles.ico
UninstallDisplayIcon={app}\{#MyAppExeName}
UninstallDisplayName={#MyAppName}
OutputDir=..\..\target\installer\inno
OutputBaseFilename=rustyfiles-{#MyAppVersion}-Setup
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
CloseApplications=force
CloseApplicationsFilter=rustyfiles.exe,directlook.exe,rustyfiles-shellguard.exe,rustyfiles-elevated.exe

[Languages]
Name: "chinesesimplified"; MessagesFile: "ChineseSimplified.isl"
Name: "english"; MessagesFile: "compiler:Default.isl"

[CustomMessages]
english.IntegrationGroup=System integration:
english.AutoStartTask=Start silently with Windows (stay in background)
english.DefaultFmTask=Set as default file manager and handle Win + E
english.DialogsTask=Replace Open / Save file dialogs in other apps
english.ConfigGroup=Default settings:
english.ResetConfigTask=Reset to recommended default settings (overwrites existing settings.toml)

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"
Name: "autostart"; Description: "{cm:AutoStartTask}"; GroupDescription: "{cm:IntegrationGroup}"
Name: "defaultfm"; Description: "{cm:DefaultFmTask}"; GroupDescription: "{cm:IntegrationGroup}"
Name: "dialogs"; Description: "{cm:DialogsTask}"; GroupDescription: "{cm:IntegrationGroup}"
Name: "resetconfig"; Description: "{cm:ResetConfigTask}"; GroupDescription: "{cm:ConfigGroup}"; Flags: unchecked

[Files]
Source: "..\..\target\release\rustyfiles.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\target\release\directlook.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\target\release\rustyfiles-shellguard.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\target\release\rustyfiles-elevated.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\target\release\rustyfiles_dialog.dll"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; WorkingDir: "{app}"; AppUserModelID: "velopack.rustyfiles"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; WorkingDir: "{app}"; Tasks: desktopicon

[Registry]
; Optional: start silently in background on Windows sign-in
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "rustyfiles"; ValueData: """{app}\{#MyAppExeName}"" --background"; Tasks: autostart; Flags: uninsdeletevalue
; Optional: register as default file manager & Win+E handler (per-user HKCU)
Root: HKCU; Subkey: "Software\Classes\Folder\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#MyAppExeName}"" ""%1"""; Tasks: defaultfm
Root: HKCU; Subkey: "Software\Classes\Folder\shell\open\command"; ValueType: string; ValueName: "DelegateExecute"; ValueData: ""; Tasks: defaultfm
Root: HKCU; Subkey: "Software\Classes\Folder\shell\explore\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#MyAppExeName}"" ""%1"""; Tasks: defaultfm
Root: HKCU; Subkey: "Software\Classes\Folder\shell\explore\command"; ValueType: string; ValueName: "DelegateExecute"; ValueData: ""; Tasks: defaultfm
Root: HKCU; Subkey: "Software\Classes\Directory\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#MyAppExeName}"" ""%1"""; Tasks: defaultfm
Root: HKCU; Subkey: "Software\Classes\Directory\shell\open\command"; ValueType: string; ValueName: "DelegateExecute"; ValueData: ""; Tasks: defaultfm
Root: HKCU; Subkey: "Software\Classes\Directory\shell\explore\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#MyAppExeName}"" ""%1"""; Tasks: defaultfm
Root: HKCU; Subkey: "Software\Classes\Directory\shell\explore\command"; ValueType: string; ValueName: "DelegateExecute"; ValueData: ""; Tasks: defaultfm
Root: HKCU; Subkey: "Software\Classes\Drive\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#MyAppExeName}"" ""%1"""; Tasks: defaultfm
Root: HKCU; Subkey: "Software\Classes\Drive\shell\open\command"; ValueType: string; ValueName: "DelegateExecute"; ValueData: ""; Tasks: defaultfm
Root: HKCU; Subkey: "Software\Classes\Drive\shell\explore\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#MyAppExeName}"" ""%1"""; Tasks: defaultfm
Root: HKCU; Subkey: "Software\Classes\Drive\shell\explore\command"; ValueType: string; ValueName: "DelegateExecute"; ValueData: ""; Tasks: defaultfm
Root: HKCU; Subkey: "Software\Classes\CLSID\{{52205fd8-5dfb-447d-801a-d0b52f2e83e1}\shell\opennewwindow\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#MyAppExeName}"""; Tasks: defaultfm
Root: HKCU; Subkey: "Software\Classes\CLSID\{{52205fd8-5dfb-447d-801a-d0b52f2e83e1}\shell\opennewwindow\command"; ValueType: string; ValueName: "DelegateExecute"; ValueData: ""; Tasks: defaultfm

[Run]
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall add rule name=""rustyfiles Ferry (UDP-In)"" dir=in action=allow program=""{app}\{#MyAppExeName}"" protocol=UDP profile=any enable=yes"; Flags: runhidden waituntilterminated; Check: IsAdminInstallMode
Filename: "{app}\{#MyAppExeName}"; Parameters: "--register-dialogs"; Tasks: dialogs; Flags: runhidden waituntilterminated
Filename: "{app}\{#MyAppExeName}"; Description: "{cm:LaunchProgram,{#MyAppName}}"; Flags: nowait postinstall skipifsilent

[Code]
procedure StopRunningApp();
var
  ResultCode: Integer;
begin
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/F /IM rustyfiles.exe /IM directlook.exe /IM rustyfiles-shellguard.exe /IM rustyfiles-elevated.exe', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  Sleep(300);
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  StopRunningApp();
  Result := '';
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  SettingsFile: String;
begin
  if CurStep = ssPostInstall then
  begin
    if WizardIsTaskSelected('resetconfig') then
    begin
      SettingsFile := ExpandConstant('{userappdata}\rustyfiles\settings.toml');
      if FileExists(SettingsFile) then
        DeleteFile(SettingsFile);
    end;
  end;
end;

procedure DeleteSubkeyIfOurs(Subkey, CommandSubkey: String);
var
  Val: String;
begin
  if RegQueryStringValue(HKCU, CommandSubkey, '', Val) then
  begin
    if Pos('rustyfiles', Lowercase(Val)) > 0 then
      RegDeleteKeyIncludingSubkeys(HKCU, Subkey);
  end;
end;

function InitializeUninstall(): Boolean;
begin
  StopRunningApp();
  Result := True;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  Exts: array of String;
  I: Integer;
begin
  if CurUninstallStep = usUninstall then
  begin
    RegDeleteValue(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Run', 'rustyfiles');
    RegDeleteValue(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Run', 'DirectLook');

    DeleteSubkeyIfOurs('Software\Classes\Folder\shell\open', 'Software\Classes\Folder\shell\open\command');
    DeleteSubkeyIfOurs('Software\Classes\Folder\shell\explore', 'Software\Classes\Folder\shell\explore\command');
    DeleteSubkeyIfOurs('Software\Classes\Directory\shell\open', 'Software\Classes\Directory\shell\open\command');
    DeleteSubkeyIfOurs('Software\Classes\Directory\shell\explore', 'Software\Classes\Directory\shell\explore\command');
    DeleteSubkeyIfOurs('Software\Classes\Drive\shell\open', 'Software\Classes\Drive\shell\open\command');
    DeleteSubkeyIfOurs('Software\Classes\Drive\shell\explore', 'Software\Classes\Drive\shell\explore\command');
    DeleteSubkeyIfOurs('Software\Classes\CLSID\{52205fd8-5dfb-447d-801a-d0b52f2e83e1}', 'Software\Classes\CLSID\{52205fd8-5dfb-447d-801a-d0b52f2e83e1}\shell\opennewwindow\command');
    DeleteSubkeyIfOurs('Software\Classes\CompressedFolder\shell\open', 'Software\Classes\CompressedFolder\shell\open\command');
    DeleteSubkeyIfOurs('Software\Classes\ArchiveFolder\shell\open', 'Software\Classes\ArchiveFolder\shell\open\command');
    DeleteSubkeyIfOurs('Software\Classes\CLSID\{DC1C5A9C-E88A-4dde-A5A1-60F82A20AEF7}', 'Software\Classes\CLSID\{DC1C5A9C-E88A-4dde-A5A1-60F82A20AEF7}\InprocServer32');
    DeleteSubkeyIfOurs('Software\Classes\CLSID\{C0B4E2F3-BA21-4773-8DBA-335EC946EB8B}', 'Software\Classes\CLSID\{C0B4E2F3-BA21-4773-8DBA-335EC946EB8B}\InprocServer32');

    RegDeleteKeyIncludingSubkeys(HKCU, 'Software\Classes\rustyfiles.Archive');
    RegDeleteKeyIncludingSubkeys(HKCU, 'Software\rustyfiles');
    RegDeleteValue(HKCU, 'Software\RegisteredApplications', 'rustyfiles');

    Exts := ['.zip', '.7z', '.rar', '.tar', '.tgz', '.txz', '.tzst', '.tbz2', '.tbz'];
    for I := 0 to GetArrayLength(Exts) - 1 do
      RegDeleteValue(HKCU, 'Software\Classes\' + Exts[I] + '\OpenWithProgids', 'rustyfiles.Archive');
  end;
end;
