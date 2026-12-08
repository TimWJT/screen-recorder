; Inno Setup script for the Windows installer. CI passes /DAppVersion=x.y.z.
; Build locally with: iscc /DAppVersion=1.0.0 installer\screen-recorder.iss
;
; A signed release build also passes /DSignedSetup (matching SignPath two-step signing).

#ifndef AppVersion
  #define AppVersion "0.0.0"
#endif

[Setup]
AppId={{8E4B2F9A-7D1C-4A3E-B502-9F3C1D8E4A72}
AppName=Screen Recorder
AppVersion={#AppVersion}
AppPublisher=Tim
AppPublisherURL=https://github.com/TimWJT/screen-recorder
AppSupportURL=https://github.com/TimWJT/screen-recorder/issues
VersionInfoProductName=Screen Recorder
VersionInfoVersion={#AppVersion}.0
VersionInfoTextVersion={#AppVersion}
VersionInfoProductVersion={#AppVersion}.0
VersionInfoProductTextVersion={#AppVersion}
DefaultDirName={localappdata}\Programs\Screen Recorder
DefaultGroupName=Screen Recorder
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
LicenseFile=..\LICENSE
InfoBeforeFile=..\PRIVACY.md
OutputDir=..\dist
OutputBaseFilename=ScreenRecorder_{#AppVersion}_x64-setup
SetupIconFile=..\assets\icon.ico
UninstallDisplayIcon={app}\screen-recorder.exe
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
AppMutex=TimWJT.ScreenRecorder.Instance
CloseApplications=yes
#ifdef SignedSetup
SignedUninstaller=yes
SignedUninstallerDir=signing
#endif

[Tasks]
Name: "startup"; Description: "Start with Windows (stays in the tray)"; GroupDescription: "Options:"; Flags: unchecked; Check: not IsUpgrade

[Files]
Source: "..\target\release\screen-recorder.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"; DestName: "LICENSE.txt"; Flags: ignoreversion
Source: "..\PRIVACY.md"; DestDir: "{app}"; DestName: "PRIVACY.txt"; Flags: ignoreversion

[Icons]
Name: "{group}\Screen Recorder"; Filename: "{app}\screen-recorder.exe"
Name: "{group}\Uninstall Screen Recorder"; Filename: "{uninstallexe}"

[Registry]
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "ScreenRecorder"; ValueData: """{app}\screen-recorder.exe"" --tray"; Flags: uninsdeletevalue; Tasks: startup
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: none; ValueName: "ScreenRecorder"; Flags: uninsdeletevalue dontcreatekey

[Run]
Filename: "{app}\screen-recorder.exe"; Description: "Start Screen Recorder now"; Flags: nowait postinstall skipifsilent
; An update from inside the app runs setup silently; restart the app afterwards.
Filename: "{app}\screen-recorder.exe"; Parameters: "--tray"; Flags: nowait; Check: WizardSilent

[UninstallRun]
Filename: "{app}\screen-recorder.exe"; Parameters: "--quit"; Flags: runhidden waituntilterminated; RunOnceId: "StopScreenRecorder"

[UninstallDelete]
Type: filesandordirs; Name: "{userappdata}\ScreenRecorder"

[Code]
const
  UninstallKey = 'Software\Microsoft\Windows\CurrentVersion\Uninstall\{#SetupSetting("AppId")}_is1';

function IsUpgrade: Boolean;
begin
  Result := RegValueExists(HKCU, ExpandConstant(UninstallKey), 'UninstallString');
end;

{ Ask a running copy to close before the AppMutex check, so (un)installing over a copy sitting in
  the tray doesn't stop with "Screen Recorder is running" (a silent uninstall just gave up). }
procedure StopRunningApp(const Exe: String);
var
  Code: Integer;
begin
  if FileExists(Exe) then
    Exec(Exe, '--quit', '', SW_HIDE, ewWaitUntilTerminated, Code);
end;

function InitializeSetup: Boolean;
var
  Dir: String;
begin
  if RegQueryStringValue(HKCU, ExpandConstant(UninstallKey), 'InstallLocation', Dir) then
    StopRunningApp(AddBackslash(RemoveQuotes(Dir)) + 'screen-recorder.exe');
  Result := True;
end;

function InitializeUninstall: Boolean;
begin
  StopRunningApp(ExpandConstant('{app}\screen-recorder.exe'));
  Result := True;
end;
