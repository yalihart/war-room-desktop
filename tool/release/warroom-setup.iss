; Stock per-user Inno Setup installer for War Room (Windows x64).
; Installs to %LOCALAPPDATA%\Programs\War Room without admin rights so the in-app updater can update in place.

#ifndef MyAppVersion
  #define MyAppVersion "0.1.1"
#endif

[Setup]
AppId={{7D8E9B2F-3C4A-4B5D-9E1F-6A2B8C4D5E6F}
AppName=War Room
AppVersion={#MyAppVersion}
AppPublisher=Yali Hart
DefaultDirName={localappdata}\Programs\War Room
DefaultGroupName=War Room
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
OutputDir={#MyOutDir}
OutputBaseFilename=warroom-windows-x64-setup
SetupIconFile={#MyIconFile}
UninstallDisplayIcon={app}\warroom.exe
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"
Name: "hebrew"; MessagesFile: "compiler:Languages\Hebrew.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "{#MyExePath}"; DestDir: "{app}"; DestName: "warroom.exe"; Flags: ignoreversion
Source: "{#MySoundsDir}\*"; DestDir: "{app}\sounds"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{autoprograms}\War Room"; Filename: "{app}\warroom.exe"
Name: "{autodesktop}\War Room"; Filename: "{app}\warroom.exe"; Tasks: desktopicon

[Run]
Filename: "{app}\warroom.exe"; Description: "{cm:LaunchProgram,War Room}"; Flags: nowait postinstall skipifsilent
