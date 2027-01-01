; Per-user install: the backend, frame mappings and tray belong to this user.
; "bootrecord" (ticked on a new install): a Task Scheduler task starts the backend
; when Windows starts, as this user, before anyone signs in; registering and
; removing it asks for an administrator's permission (neurowatch-ui.exe service
; install --at-boot).
#ifndef AppVersion
  #error AppVersion must be supplied by package_windows.ps1
#endif
#ifndef BundleDir
  #error BundleDir must be supplied by package_windows.ps1
#endif
#ifndef OutputDir
  #error OutputDir must be supplied by package_windows.ps1
#endif
#ifndef AppIcon
  #error AppIcon must be supplied by package_windows.ps1
#endif

[Setup]
AppId={{CDAA8C42-A8C6-4F7F-8A44-53B962D38052}
AppName=NeuroWatch
AppVersion={#AppVersion}
AppPublisher=NeuroWatch
DefaultDirName={localappdata}\Programs\NeuroWatch
DefaultGroupName=NeuroWatch
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
OutputDir={#OutputDir}
OutputBaseFilename=neurowatch-{#AppVersion}-windows-x86_64-setup
LicenseFile={#BundleDir}\LICENSE
SetupIconFile={#AppIcon}
UninstallDisplayIcon={app}\app\neurowatch-ui\neurowatch-ui.exe
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
CloseApplications=yes
RestartApplications=no
SetupLogging=yes
; "Record from boot" is ticked only on a new install with the wizard showing
; (CurPageChanged). An update offers it unticked: leaving it so changes nothing,
; and an update never turns it back on after it was turned off in Settings. A
; silent install turns it on only with /TASKS="bootrecord".
UsePreviousTasks=no

[Tasks]
Name: desktopicon; Description: "Create a desktop shortcut"; Flags: unchecked
Name: bootrecord; Description: "Start recording when Windows starts, before anyone signs in (asks for an administrator's permission)"; Flags: unchecked

[Files]
Source: "{#BundleDir}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{group}\NeuroWatch"; Filename: "{app}\app\neurowatch-ui\neurowatch-ui.exe"; WorkingDir: "{app}"; AppUserModelID: "NeuroWatch.NeuroWatch"
Name: "{autodesktop}\NeuroWatch"; Filename: "{app}\app\neurowatch-ui\neurowatch-ui.exe"; WorkingDir: "{app}"; AppUserModelID: "NeuroWatch.NeuroWatch"; Tasks: desktopicon

[Run]
Filename: "{app}\app\neurowatch-ui\neurowatch-ui.exe"; Description: "Open NeuroWatch"; Flags: nowait postinstall skipifsilent

[Code]
// An update says so, and leaves nothing of the old version behind: after the
// new files are copied, anything under the program folders that this build's
// file list (.neurowatch-files, package_windows.ps1) does not name was left by
// an earlier version. A stale neurowatch-<old>.dist-info made the window show
// the old version, and old DLLs or GStreamer plugins could be loaded.
const
  // Where Setup records this installation: the AppId plus "_is1".
  UninstallKey = 'Software\Microsoft\Windows\CurrentVersion\Uninstall\{CDAA8C42-A8C6-4F7F-8A44-53B962D38052}_is1';
  ManifestName = '.neurowatch-files';
  FileAttributeReparsePoint = $400;

var
  PreviousVersion: String;
  RemovedFiles: Integer;
  // The service was running before the update stopped it: it is started
  // again on the new version (and the tray with it), so recording goes on.
  ServiceWasRunning: Boolean;
  ServiceRestarted: Boolean;
  // The service was stopped for the update and not started again yet.
  ServiceStopped: Boolean;
  // "Record from boot" was ticked, and whether it was turned on.
  BootStartWanted: Boolean;
  BootStartRegistered: Boolean;
  // It was ticked once on a new install: going back keeps the user's choice.
  BootStartOffered: Boolean;

function RunServiceCommand(const Command: String): Boolean;
var
  Exe: String;
  ExitCode: Integer;
begin
  Exe := ExpandConstant('{app}\app\neurowatch-ui\neurowatch-ui.exe');
  Result := True;
  if FileExists(Exe) then
    Result := Exec(Exe, 'service ' + Command, ExpandConstant('{app}'),
      SW_HIDE, ewWaitUntilTerminated, ExitCode) and (ExitCode = 0);
end;

// Whether the installed version's service is running (`service status` exits 0).
function ServiceRunning(): Boolean;
var
  Exe: String;
  ExitCode: Integer;
begin
  Exe := ExpandConstant('{app}\app\neurowatch-ui\neurowatch-ui.exe');
  Result := FileExists(Exe) and Exec(Exe, 'service status', ExpandConstant('{app}'),
    SW_HIDE, ewWaitUntilTerminated, ExitCode) and (ExitCode = 0);
end;

// After the update: the service on the new version, in the mode it ran in,
// changing nothing about what starts at sign-in; and the tray, when NeuroWatch
// starts at sign-in (Restart Manager closed the old one to replace its files).
procedure RestartService();
var
  ExitCode: Integer;
begin
  if not ServiceWasRunning then
    Exit;
  ServiceStopped := False;
  ServiceRestarted := RunServiceCommand('start --no-autostart');
  if ServiceRestarted then
    Log('NeuroWatch service started again')
  else
    Log('NeuroWatch service did not start after the update');
  if RegValueExists(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Run', 'NeuroWatch') then
    Exec(ExpandConstant('{app}\app\neurowatch-ui\neurowatch-ui.exe'), '--tray', ExpandConstant('{app}'),
      SW_SHOWNORMAL, ewNoWait, ExitCode);
end;

// "Record from boot", when ticked: NeuroWatch registers its startup task,
// asking Windows for an administrator's permission. Before RestartService, so
// the recorder starts again through that task, outside this sign-in session.
procedure RegisterBootStart();
begin
  BootStartWanted := WizardIsTaskSelected('bootrecord');
  if not BootStartWanted then
    Exit;
  WizardForm.StatusLabel.Caption := 'Setting NeuroWatch to record from boot...';
  BootStartRegistered := RunServiceCommand('install --at-boot');
  if BootStartRegistered then
    Log('NeuroWatch records from boot (startup task registered)')
  else
    Log('NeuroWatch could not register its startup task');
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  Result := '';
  ServiceWasRunning := ServiceRunning();
  if ServiceWasRunning then
    Log('NeuroWatch service is running: it is started again after the update');
  ServiceStopped := ServiceWasRunning;
  if not RunServiceCommand('stop') then
  begin
    Result := 'NeuroWatch could not stop recording. Stop it from the tray, then retry the update.';
    // It may have stopped, only not in time: an update that does not go ahead
    // must not leave the cameras unrecorded.
    Log('The update does not go ahead: starting the NeuroWatch service again');
    RestartService();
  end;
end;

// Setup ends. An update that stopped the service and was then cancelled or
// rolled back starts it again, on the version that is still installed.
procedure DeinitializeSetup();
begin
  if not ServiceStopped then
    Exit;
  Log('The update did not finish: starting the NeuroWatch service again');
  RestartService();
end;

// How many NeuroWatch windows, tray icons and other commands run from this
// installation; Close ends them. Another copy, in another folder or of another
// Windows account, is left alone.
function AppProcesses(const Close: Boolean): Integer;
var
  Locator, Service, Found, Process, Path: Variant;
  Exe, Running: String;
  I: Integer;
begin
  Result := 0;
  Exe := Lowercase(ExpandConstant('{app}\app\neurowatch-ui\neurowatch-ui.exe'));
  try
    Locator := CreateOleObject('WbemScripting.SWbemLocator');
    Service := Locator.ConnectServer('.', 'root\CIMV2');
    Found := Service.ExecQuery('SELECT * FROM Win32_Process WHERE Name = ''neurowatch-ui.exe''');
    for I := 0 to Found.Count - 1 do
    begin
      Process := Found.ItemIndex(I);
      Path := Process.ExecutablePath;
      // Null for a process of another account.
      if not VarIsNull(Path) then
      begin
        Running := Path;
        if Lowercase(Running) = Exe then
        begin
          Result := Result + 1;
          if Close then
            Process.Terminate();
        end;
      end;
    end;
  except
    Log('Could not look for running NeuroWatch windows: ' + GetExceptionMessage);
  end;
end;

// The open window and the tray icon keep their own files in use: left running,
// those files stayed behind and the icon outlived the app.
procedure CloseApp();
var
  Closed, Waited: Integer;
begin
  Closed := AppProcesses(True);
  if Closed = 0 then
    Exit;
  Waited := 0;
  while (Waited < 10000) and (AppProcesses(False) > 0) do
  begin
    Sleep(250);
    Waited := Waited + 250;
  end;
  Log('Closed ' + IntToStr(Closed) + ' NeuroWatch window(s) or tray icon(s)');
end;

// Stops the recorder, removes its startup entries and closes the app. False,
// saying why, when the recorder cannot be stopped or its startup entries cannot
// be removed: `service uninstall` exits non-zero when the startup task of
// "Record from boot" stays registered (the administrator prompt was refused, or
// removing it failed), so it never outlives the app.
function StopForUninstall(): Boolean;
begin
  Result := RunServiceCommand('stop');
  if not Result then
  begin
    SuppressibleMsgBox('NeuroWatch could not stop recording. Stop it from the tray icon, then uninstall again.', mbError, MB_OK, IDOK);
    Exit;
  end;
  Result := RunServiceCommand('uninstall');
  if not Result then
  begin
    SuppressibleMsgBox('NeuroWatch could not remove its startup entries. Removing record from boot needs an administrator''s permission. Accept the prompt, or turn Record from boot off in NeuroWatch, Settings, Startup, then uninstall again.', mbError, MB_OK, IDOK);
    Exit;
  end;
  CloseApp();
  // The tray may have started the recorder again before it was closed.
  if ServiceRunning() then
    Result := RunServiceCommand('stop');
end;

// Runs once the user has confirmed the uninstall, before anything is removed.
// Not in InitializeUninstall: that runs before the question, and answering No
// left the cameras unrecorded.
procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep <> usAppMutexCheck then
    Exit;
  ServiceWasRunning := ServiceRunning();
  if not StopForUninstall() then
  begin
    Log('The uninstall does not go ahead: starting the NeuroWatch service again');
    RestartService();
    Abort;
  end;
end;

function InitializeSetup(): Boolean;
begin
  if not RegQueryStringValue(HKA, UninstallKey, 'DisplayVersion', PreviousVersion) then
    PreviousVersion := '';
  if PreviousVersion <> '' then
    Log('Updating NeuroWatch ' + PreviousVersion + ' to {#AppVersion}');
  Result := True;
end;

// What NeuroWatch does on the internet by itself, shown after the license on
// every install and update, before anything is installed. A silent install
// shows no wizard pages, so it never waits on this one.
procedure AddInternetUsePage();
begin
  CreateOutputMsgMemoPage(wpLicense, 'Internet use',
    'What NeuroWatch does on the internet by itself.',
    'Please read this before you continue.',
    'Checking for new versions' + #13#10 +
    'By default, while the NeuroWatch window is open, NeuroWatch checks for a new ' +
    'version when the window opens and about once an hour after that. It downloads ' +
    'the public list of releases from ' +
    'https://neurowatch.app/v1/downloads?version=latest.' + #13#10#13#10 +
    'Apart from what every web request carries, the request contains only that ' +
    'address and the name NeuroWatch-UpdateCheck. It does not contain your NeuroWatch ' +
    'version, cameras, recordings, settings, account or any ID for you or this ' +
    'computer. Like any website, neurowatch.app sees your IP address.' + #13#10#13#10 +
    'When a new version is out, NeuroWatch shows a notice. It never downloads or ' +
    'installs a new version by itself.' + #13#10#13#10 +
    'This is the only connection NeuroWatch makes to the internet by itself.' + #13#10#13#10 +
    'Installing plugins when you ask' + #13#10 +
    'NeuroWatch Motion and NeuroWatch Detect can be installed from the Plugins page. ' +
    'NeuroWatch downloads them only when an administrator clicks Install and Enable, ' +
    'Update or Reinstall, and looks for a newer version only when one clicks Check for ' +
    'Update. It then connects only to GitHub: github.com, objects.githubusercontent.com ' +
    'and release-assets.githubusercontent.com. The requests carry the name ' +
    'NeuroWatch-PluginInstall and nothing about you, this computer, your cameras or your ' +
    'NeuroWatch version. Like any website, GitHub sees your IP address. A download is ' +
    'installed only if it matches the checksums signed by the plugin''s own release.' + #13#10#13#10 +
    'Your video stays on this computer' + #13#10 +
    'Video, recordings and camera events leave this computer only if you set that up ' +
    'yourself, for example NeuroWatch Cloud, Cloud Backup, alerts, MQTT or analytics ' +
    'plugins.' + #13#10#13#10 +
    'NeuroWatch also connects to the cameras you add, and searches your local network ' +
    'for cameras when you ask it to.');
end;

procedure InitializeWizard();
begin
  AddInternetUsePage();
  if PreviousVersion <> '' then
    CreateOutputMsgPage(wpWelcome, 'Update NeuroWatch',
      'NeuroWatch ' + PreviousVersion + ' is installed on this computer.',
      'Setup updates it to version {#AppVersion}. The old version''s program files are ' +
      'replaced and any it leaves behind are removed, so nothing of it stays mixed with ' +
      'the new version.' + #13#10#13#10 +
      'Your settings, cameras and recordings are kept. Recording pauses briefly while ' +
      'NeuroWatch updates.');
end;

function IsOwnTopLevel(const Name: String): Boolean;
var
  Lower: String;
begin
  Lower := Lowercase(Name);
  Result := (Lower = 'app') or (Lower = 'bin') or (Lower = 'gstreamer') or
    (Lower = 'license') or (Lower = 'notice') or (Lower = 'third_party_notices.md') or
    (Lower = 'neurowatch.ps1') or
    (Lower = 'neurowatch.cmd') or (Lower = ManifestName) or (Pos('unins', Lower) = 1);
end;

// Whether {app} holds NeuroWatch alone, so its bin and gstreamer folders are
// NeuroWatch's too: it may have been installed into a shared folder.
function AppFolderIsOwn(const Root: String): Boolean;
var
  FindRec: TFindRec;
begin
  Result := True;
  if FindFirst(Root + '\*', FindRec) then
  try
    repeat
      if (FindRec.Name <> '.') and (FindRec.Name <> '..') and not IsOwnTopLevel(FindRec.Name) then
      begin
        Log('Not only NeuroWatch in ' + Root + ' (' + FindRec.Name + '): checking app\neurowatch-ui only');
        Result := False;
      end;
    until (not Result) or (not FindNext(FindRec));
  finally
    FindClose(FindRec);
  end;
end;

// Removes the files under Root\Relative (no trailing backslash) that Listed
// does not name, and the folders that leaves empty.
procedure RemoveUnlisted(const Root, Relative: String; Listed: TStringList);
var
  FindRec: TFindRec;
  Entry: String;
begin
  if not FindFirst(Root + '\' + Relative + '\*', FindRec) then
    Exit;
  try
    repeat
      if (FindRec.Name <> '.') and (FindRec.Name <> '..') then
      begin
        Entry := Relative + '\' + FindRec.Name;
        if (FindRec.Attributes and FILE_ATTRIBUTE_DIRECTORY) <> 0 then
        begin
          if (FindRec.Attributes and FileAttributeReparsePoint) = 0 then
            RemoveUnlisted(Root, Entry, Listed);
          if Listed.IndexOf(Entry + '\') < 0 then
            RemoveDir(Root + '\' + Entry);
        end
        else if Listed.IndexOf(Entry) < 0 then
        begin
          if DeleteFile(Root + '\' + Entry) then
          begin
            RemovedFiles := RemovedFiles + 1;
            Log('Removed what an earlier version left: ' + Entry);
          end
          else
            Log('Could not remove ' + Entry);
        end;
      end;
    until not FindNext(FindRec);
  finally
    FindClose(FindRec);
  end;
end;

procedure RemoveLeftovers();
var
  Root: String;
  Lines: TArrayOfString;
  Listed: TStringList;
  I: Integer;
begin
  Root := ExpandConstant('{app}');
  if not LoadStringsFromFile(Root + '\' + ManifestName, Lines) then
  begin
    Log('No ' + ManifestName + ' in ' + Root + ': nothing checked');
    Exit;
  end;
  // Sorted: IndexOf searches it quickly, ignoring case like Windows does.
  Listed := TStringList.Create;
  try
    Listed.Sorted := True;
    for I := 0 to GetArrayLength(Lines) - 1 do
      if Lines[I] <> '' then
        Listed.Add(Lines[I]);
    if AppFolderIsOwn(Root) then
    begin
      RemoveUnlisted(Root, 'app', Listed);
      RemoveUnlisted(Root, 'bin', Listed);
      RemoveUnlisted(Root, 'gstreamer', Listed);
    end
    else
      RemoveUnlisted(Root, 'app\neurowatch-ui', Listed);
  finally
    Listed.Free;
  end;
  Log('Removed ' + IntToStr(RemovedFiles) + ' file(s) left over from an earlier version');
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if CurStep = ssPostInstall then
  begin
    WizardForm.StatusLabel.Caption := 'Removing files the previous version left behind...';
    RemoveLeftovers();
    RegisterBootStart();
    if ServiceWasRunning then
      WizardForm.StatusLabel.Caption := 'Starting NeuroWatch again...';
    RestartService();
  end;
end;

procedure CurPageChanged(CurPageID: Integer);
var
  Note: String;
  Grown: Integer;
begin
  // A new install records from boot unless the user unticks it.
  if (CurPageID = wpSelectTasks) and (PreviousVersion = '') and not WizardSilent
    and not BootStartOffered then
  begin
    BootStartOffered := True;
    WizardSelectTasks('bootrecord');
  end;
  if (CurPageID = wpFinished) and ((PreviousVersion <> '') or BootStartWanted) then
  begin
    Note := '';
    if PreviousVersion <> '' then
    begin
      Note := 'NeuroWatch was updated from ' + PreviousVersion + ' to {#AppVersion}.';
      if RemovedFiles > 0 then
        Note := Note + ' ' + IntToStr(RemovedFiles) + ' file(s) left over from the old version were removed.';
      if ServiceRestarted then
        Note := Note + ' NeuroWatch is recording again on the new version.'
      else if ServiceWasRunning then
        Note := Note + ' NeuroWatch could not start again by itself: open NeuroWatch to start recording.';
    end;
    if BootStartRegistered then
      Note := Trim(Note + ' NeuroWatch records from boot: it starts when Windows starts, before anyone signs in. It then reaches this computer''s own drives only, not network folders.')
    else if BootStartWanted then
      Note := Trim(Note + ' NeuroWatch could not be set to record from boot (it needs an administrator''s permission): turn it on in NeuroWatch, Settings, Startup.');
    WizardForm.FinishedLabel.Caption := Note + #13#10#13#10 + WizardForm.FinishedLabel.Caption;
    Grown := WizardForm.AdjustLabelHeight(WizardForm.FinishedLabel);
    WizardForm.RunList.Top := WizardForm.RunList.Top + Grown;
  end;
end;

// User configuration and recordings live outside {app} and are preserved.
