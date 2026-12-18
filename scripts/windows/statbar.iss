; StatBar Windows 安装器（Inno Setup 6）。未签名、未公证。
; 构建（Windows 上）：
;   cargo build --release --locked
;   ISCC.exe /DMyAppVersion=0.6.0 scripts\windows\statbar.iss
; 产物：target\installer\StatBar-<版本>-setup.exe
; 说明：目标 Windows 10 1809+ x64；按用户安装（不需要管理员），卸载时清理开机自启项。

#define MyAppName "StatBar"
#ifndef MyAppVersion
  #define MyAppVersion "0.6.0"
#endif
#define MyAppExe "statbar.exe"

[Setup]
AppId={{B7E2C1A4-5D3F-4A8E-9C61-2F0B7D4E8A13}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppVerName={#MyAppName} {#MyAppVersion}
AppPublisher=dsjerry
AppPublisherURL=https://github.com/nova-fable/stat-bar
DefaultDirName={autopf}\{#MyAppName}
DefaultGroupName={#MyAppName}
DisableProgramGroupPage=yes
OutputDir=..\..\target\installer
OutputBaseFilename=StatBar-{#MyAppVersion}-setup
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0.17763
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
UninstallDisplayIcon={app}\{#MyAppExe}
CloseApplications=yes
RestartApplications=no

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "在桌面创建快捷方式 / Create a desktop shortcut"; GroupDescription: "附加图标 / Additional icons:"; Flags: unchecked

[Files]
Source: "..\..\target\release\{#MyAppExe}"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{group}\{#MyAppName}"; Filename: "{app}\{#MyAppExe}"
Name: "{group}\{cm:UninstallProgram,{#MyAppName}}"; Filename: "{uninstallexe}"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExe}"; Tasks: desktopicon

[Registry]
; 应用内「开机自启」写入的 Run 值，卸载时一并删除
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: none; ValueName: "StatBar"; Flags: uninsdeletevalue

[Run]
Filename: "{app}\{#MyAppExe}"; Description: "启动 {#MyAppName} / Launch {#MyAppName}"; Flags: nowait postinstall skipifsilent
