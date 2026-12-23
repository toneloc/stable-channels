; Stable-Channels-setup.exe, for one user and without an administrator. Built by package.ps1, which passes
; Version, Program and WebView (Microsoft's set-up program for its web view).

[Setup]
AppId={{04F04F76-861E-463C-BAD5-8794B6EA09FB}
AppName=Stable Channels
AppVersion={#Version}
AppPublisher=Stable Channels
AppPublisherURL=https://stablechannels.com
AppSupportURL=https://stablechannels.com
VersionInfoVersion={#Version}
DefaultDirName={autopf}\Stable Channels
DisableDirPage=yes
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
MinVersion=10.0.17763
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
SetupIconFile=icon.ico
UninstallDisplayIcon={app}\Stable Channels.exe
UninstallDisplayName=Stable Channels
OutputBaseFilename=Stable-Channels-setup
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
; The running app is asked to end below, so its wallet stops cleanly.
CloseApplications=no

[Tasks]
Name: desktopicon; Description: "Add an icon to the desktop"; Flags: unchecked

[Files]
Source: "{#Program}"; DestDir: "{app}"; DestName: "Stable Channels.exe"; Flags: ignoreversion
Source: "..\..\..\COPYING"; DestDir: "{app}"; DestName: "COPYING.txt"; Flags: ignoreversion
Source: "{#WebView}"; DestDir: "{tmp}"; DestName: "webview.exe"; Flags: deleteafterinstall; Check: NeedsWebView

[Icons]
; Windows shows notifications only for a program whose Start menu entry has the same id.
Name: "{autoprograms}\Stable Channels"; Filename: "{app}\Stable Channels.exe"; AppUserModelID: "com.stablechannels.mac"
Name: "{autodesktop}\Stable Channels"; Filename: "{app}\Stable Channels.exe"; AppUserModelID: "com.stablechannels.mac"; Tasks: desktopicon

[Run]
Filename: "{tmp}\webview.exe"; Parameters: "/silent /install"; StatusMsg: "Installing Microsoft's web view..."; Check: NeedsWebView
Filename: "{app}\Stable Channels.exe"; Description: "Open Stable Channels"; Flags: nowait postinstall skipifsilent

[Code]
const
  WebViewId = 'Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}';
  StillRunning = 'Stable Channels is still running. Quit it with its icon in the tray, then try again.';

function HasWebView(Root: Integer; Folder: String): Boolean;
var
  Found: String;
begin
  Result := RegQueryStringValue(Root, Folder + WebViewId, 'pv', Found) and (Found <> '') and (Found <> '0.0.0.0');
end;

function NeedsWebView: Boolean;
begin
  Result := not (HasWebView(HKLM, 'SOFTWARE\WOW6432Node\') or HasWebView(HKLM, 'SOFTWARE\') or HasWebView(HKCU, 'Software\'));
end;

{ Ends the copy that runs. False when it goes on. }
function Ended: Boolean;
var
  App: String;
  Code: Integer;
begin
  App := ExpandConstant('{app}\Stable Channels.exe');
  Result := not FileExists(App) or (Exec(App, '--quit', '', SW_HIDE, ewWaitUntilTerminated, Code) and (Code = 0));
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  Result := '';
  if not Ended then
    Result := StillRunning;
end;

function InitializeUninstall: Boolean;
begin
  Result := Ended;
  if not Result then
    MsgBox(StillRunning, mbError, MB_OK);
end;

{ The wallet itself stays on the computer. }
procedure CurUninstallStepChanged(Step: TUninstallStep);
begin
  if Step = usPostUninstall then
    RegDeleteValue(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Run', 'Stable Channels');
end;
