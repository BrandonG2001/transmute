; Inno Setup script for Transmute.
;
; Packs the portable folder made by scripts\package.ps1 (dist\transmute) into a
; single setup .exe. Build it with scripts\build_installer.ps1, which runs
; package.ps1 first and passes the version from Cargo.toml.
;
; The installed layout is identical to the portable one (exes + data\ + tools\),
; so src\install.rs finds everything next to the program as usual. Nothing is
; written to the install folder at run time: GUI settings live in %APPDATA%
; (eframe persistence) and merge lists in %TEMP%.

#ifndef AppVersion
  #define AppVersion "0.0.0"
#endif
#ifndef SourceDir
  #define SourceDir "..\dist\transmute"
#endif
#ifndef OutputDir
  #define OutputDir "..\dist"
#endif

#define AppName "Transmute"
#define AppExe "transmute_gui.exe"

[Setup]
; Keep this AppId fixed: it is how upgrades and the uninstaller find an existing install.
AppId={{6E0B7C4A-3F2D-4C8B-9A51-2D7E8F1B4A63}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
DefaultDirName={autopf}\{#AppName}
DefaultGroupName={#AppName}
DisableProgramGroupPage=yes
; Per-user install by default (no UAC prompt); the first page offers "all users" too.
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir={#OutputDir}
OutputBaseFilename=transmute-{#AppVersion}-setup
SetupIconFile=..\assets\icon.ico
UninstallDisplayIcon={app}\{#AppExe}
UninstallDisplayName={#AppName}
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
ChangesEnvironment=yes
; Close a running copy (it locks its .exe) before replacing files.
CloseApplications=yes
VersionInfoVersion={#AppVersion}
VersionInfoProductName={#AppName}
VersionInfoDescription={#AppName} Setup

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked
Name: "addtopath"; Description: "Add the install folder to PATH (run transmute from any terminal)"; GroupDescription: "Command line:"; Flags: unchecked

[Files]
Source: "{#SourceDir}\transmute.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\transmute_gui.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\data\profiles.xml"; DestDir: "{app}\data"; Flags: ignoreversion
; Keep the user's edits to the defaults file when upgrading.
Source: "{#SourceDir}\data\profile_defaults.ini"; DestDir: "{app}\data"; Flags: onlyifdoesntexist uninsneveruninstall
Source: "{#SourceDir}\tools\*"; DestDir: "{app}\tools"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\{#AppName}"; Filename: "{app}\{#AppExe}"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\{#AppExe}"; Tasks: desktopicon

[Run]
Filename: "{app}\{#AppExe}"; Description: "{cm:LaunchProgram,{#AppName}}"; Flags: nowait postinstall skipifsilent

[Code]
const
  UserEnvKey = 'Environment';
  SystemEnvKey = 'SYSTEM\CurrentControlSet\Control\Session Manager\Environment';

// PATH lives under HKCU for a per-user install and HKLM for an all-users install.
procedure GetPathKey(var Root: Integer; var Key: String);
begin
  if IsAdminInstallMode then begin
    Root := HKEY_LOCAL_MACHINE;
    Key := SystemEnvKey;
  end else begin
    Root := HKEY_CURRENT_USER;
    Key := UserEnvKey;
  end;
end;

// Position of Dir in the ';'-separated Path (case-insensitive), or 0.
function PathEntryPos(Path, Dir: String): Integer;
begin
  Result := Pos(';' + Uppercase(Dir) + ';', ';' + Uppercase(Path) + ';');
end;

procedure AddToPath(Dir: String);
var
  Root: Integer;
  Key, Path: String;
begin
  GetPathKey(Root, Key);
  if not RegQueryStringValue(Root, Key, 'Path', Path) then
    Path := '';
  if PathEntryPos(Path, Dir) > 0 then
    exit;
  if (Path <> '') and (Path[Length(Path)] <> ';') then
    Path := Path + ';';
  RegWriteExpandStringValue(Root, Key, 'Path', Path + Dir);
end;

procedure RemoveFromPath(Dir: String);
var
  Root: Integer;
  Key, Path: String;
  P: Integer;
begin
  GetPathKey(Root, Key);
  if not RegQueryStringValue(Root, Key, 'Path', Path) then
    exit;
  P := PathEntryPos(Path, Dir);
  if P = 0 then
    exit;
  // Work on ';'+Path+';' so the entry is always surrounded by separators.
  Path := ';' + Path + ';';
  Delete(Path, P, Length(Dir) + 1);
  Path := Copy(Path, 2, Length(Path) - 2);
  RegWriteExpandStringValue(Root, Key, 'Path', Path);
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if (CurStep = ssPostInstall) and WizardIsTaskSelected('addtopath') then
    AddToPath(ExpandConstant('{app}'));
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  // Harmless if the task was never chosen: nothing matches.
  if CurUninstallStep = usPostUninstall then
    RemoveFromPath(ExpandConstant('{app}'));
end;
