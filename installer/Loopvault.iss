; Loopvault installer: per-user install, no admin rights needed.
#define AppVersion "0.2.0"

[Setup]
AppId={{6B3A2F1E-9C4D-4E8B-A1F2-7D5C3B9E0A41}
AppName=Loopvault
AppVersion={#AppVersion}
AppPublisher=Loopvault
DefaultDirName={localappdata}\Programs\Loopvault
DefaultGroupName=Loopvault
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
OutputDir=..\dist
OutputBaseFilename=Loopvault-Setup-{#AppVersion}
SetupIconFile=..\desktop\assets\loopvault.ico
UninstallDisplayIcon={app}\Loopvault.exe
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
CloseApplications=force
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible

[Tasks]
Name: "desktopicon"; Description: "Create a desktop shortcut"; Flags: unchecked
Name: "startup"; Description: "Start Loopvault with Windows (in the tray)"

[Files]
Source: "..\desktop\target\release\loopvault-desktop.exe"; DestDir: "{app}"; DestName: "Loopvault.exe"; Flags: ignoreversion

[Icons]
Name: "{group}\Loopvault"; Filename: "{app}\Loopvault.exe"
Name: "{autodesktop}\Loopvault"; Filename: "{app}\Loopvault.exe"; Tasks: desktopicon

[Registry]
; Same value the app's own "Start with Windows" tray toggle uses.
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "Loopvault"; ValueData: """{app}\Loopvault.exe"" --hidden"; Tasks: startup; Flags: uninsdeletevalue

[Run]
Filename: "{app}\Loopvault.exe"; Description: "Open Loopvault now"; Flags: nowait postinstall skipifsilent

[UninstallRun]
Filename: "{sys}\taskkill.exe"; Parameters: "/F /IM Loopvault.exe"; Flags: runhidden; RunOnceId: "StopLoopvault"

[UninstallDelete]
Type: filesandordirs; Name: "{app}"
