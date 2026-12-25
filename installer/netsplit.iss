; NetSplit installer (Inno Setup 6). Built by CI:
;   iscc /DAppVersion=0.4.1 installer\netsplit.iss

#ifndef AppVersion
  #error Pass the version: iscc /DAppVersion=x.y.z installer\netsplit.iss
#endif

[Setup]
; Identifies the app across versions. Never change it.
AppId={{7C1C0E5B-6B0B-4B3C-9B62-2D8E5F0C9A41}
AppName=NetSplit
AppVersion={#AppVersion}
AppPublisher=kylehesi
AppPublisherURL=https://github.com/kylehesi/NetSplit
AppSupportURL=https://github.com/kylehesi/NetSplit/issues
AppUpdatesURL=https://github.com/kylehesi/NetSplit/releases
AppCopyright=Copyright (c) 2026 kylehesi
VersionInfoVersion={#AppVersion}
VersionInfoProductName=NetSplit
VersionInfoDescription=NetSplit Setup
; The service runs as SYSTEM, so the app always lives in Program Files, where only
; administrators can change its files.
DefaultDirName={autopf}\NetSplit
DisableDirPage=yes
DisableProgramGroupPage=yes
PrivilegesRequired=admin
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
; PrepareToInstall stops the service and the panel itself.
CloseApplications=no
OutputDir=..\target\installer
OutputBaseFilename=NetSplit-Setup
SetupIconFile=..\crates\ui\ui\app.ico
UninstallDisplayIcon={app}\netsplit.exe
UninstallDisplayName=NetSplit
WizardStyle=modern dynamic
WizardSmallImageFile=logo.png
Compression=lzma2/max
SolidCompression=yes

[Messages]
ReadyLabel1=Setup will install NetSplit on your computer.
ReadyLabel2b=It adds a background service, a firewall rule for NetSplit's own virtual network adapter, and a Windows setting that keeps two internet connections up at the same time. Uninstalling removes all of it.

[Tasks]
; Start with Windows is on the last page instead: it belongs to the user, not to the
; administrator that Setup runs as, and an update must not turn it back on.
Name: desktopicon; Description: "Create a &desktop shortcut"; GroupDescription: "Shortcuts:"

[InstallDelete]
; Unticking the shortcut in an update removes the one from before.
Type: files; Name: "{autodesktop}\NetSplit.lnk"; Tasks: not desktopicon

[Icons]
; The service adds the Start menu shortcut itself.
Name: "{autodesktop}\NetSplit"; Filename: "{app}\netsplit.exe"; Tasks: desktopicon

[Files]
Source: "..\target\release\netsplit.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\target\release\netsplit-service.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\target\release\wintun.dll"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}\licenses"; DestName: "NetSplit.txt"; Flags: ignoreversion
Source: "..\third_party\wintun-0.14.1\wintun\LICENSE.txt"; DestDir: "{app}\licenses"; DestName: "Wintun.txt"; Flags: ignoreversion
Source: "..\target\third-party.txt"; DestDir: "{app}\licenses"; DestName: "Third-party.txt"; Flags: ignoreversion

[Run]
Filename: "{app}\netsplit.exe"; Parameters: "--start-with-windows"; Description: "Start NetSplit with Windows"; Flags: postinstall skipifsilent runasoriginaluser unchecked; Check: not StartsWithWindows
Filename: "{app}\netsplit.exe"; Description: "Open NetSplit"; Flags: nowait postinstall skipifsilent runasoriginaluser

[Code]
function StartsWithWindows: Boolean;
begin
  Result := RegValueExists(HKEY_CURRENT_USER, 'Software\Microsoft\Windows\CurrentVersion\Run', 'NetSplit');
end;

function Run(const FileName, Params: String): Integer;
begin
  if not Exec(FileName, Params, '', SW_HIDE, ewWaitUntilTerminated, Result) then
    Result := -1;
end;

{ Matches the full path, so another program called netsplit.exe is left alone. }
procedure ClosePanel;
begin
  Run(ExpandConstant('{sys}\WindowsPowerShell\v1.0\powershell.exe'),
    '-NoProfile -NonInteractive -Command "Get-Process netsplit -ErrorAction SilentlyContinue | ' +
    'Where-Object Path -eq ''' + ExpandConstant('{app}\netsplit.exe') + ''' | Stop-Process -Force"');
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  if DirExists(ExpandConstant('{app}')) then begin
    Run(ExpandConstant('{sys}\net.exe'), 'stop NetSplit');
    ClosePanel;
    Sleep(1000); { until Windows lets go of the exe files }
  end;
  Result := '';
end;

function SetupError: String;
var
  Text: AnsiString;
begin
  Result := 'unknown error';
  if LoadStringFromFile(ExpandConstant('{commonappdata}\NetSplit\setup-error.txt'), Text) then
    Result := String(Text);
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if CurStep = ssPostInstall then
    if Run(ExpandConstant('{app}\netsplit-service.exe'), 'install') <> 0 then
      SuppressibleMsgBox('The NetSplit service could not be installed: ' + SetupError, mbError, MB_OK, IDOK);
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usUninstall then begin
    ClosePanel;
    Run(ExpandConstant('{app}\netsplit-service.exe'), 'uninstall');
    RegDeleteValue(HKEY_CURRENT_USER, 'Software\Microsoft\Windows\CurrentVersion\Run', 'NetSplit');
    Sleep(1000);
  end;
  if CurUninstallStep = usPostUninstall then
    if SuppressibleMsgBox('Also delete your NetSplit rules and settings?', mbConfirmation, MB_YESNO or MB_DEFBUTTON2, IDNO) = IDYES then begin
      DelTree(ExpandConstant('{commonappdata}\NetSplit'), True, True, True);
      DelTree(ExpandConstant('{localappdata}\NetSplit'), True, True, True);
    end;
end;
