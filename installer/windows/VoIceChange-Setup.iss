; VoIceChange Manager — Скрипт сборки единого установщика Windows (.exe) для Inno Setup 6
; Сборка: iscc installer\windows\VoIceChange-Setup.iss
; Предварительно выполните: .\scripts\package_windows_release.ps1

#define MyAppName      "VoIceChange Manager"
#ifndef MyAppVersion
  #define MyAppVersion   "1.1.0"
#endif
#define MyAppPublisher "keksi4ek-nema"
#define MyAppURL       "https://github.com/keksi4ek-nema/VoiceChanger"
#define MyAppExeName   "vc-ui.exe"

[Setup]
AppId={{7D92A4C1-8B53-4E11-A72F-91C42A9F2026}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppPublisher={#MyAppPublisher}
AppPublisherURL={#MyAppURL}
AppSupportURL={#MyAppURL}/issues
DefaultDirName={autopf}\VoIceChange
DefaultGroupName=VoIceChange
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
OutputDir=..\..\dist
OutputBaseFilename=VoIceChange-Setup-{#MyAppVersion}-win64
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
LicenseFile=LICENSE_RU.txt
InfoBeforeFile=INSTALL_STEPS_RU.txt
UninstallDisplayIcon={app}\{#MyAppExeName}
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
CloseApplications=yes
AppMutex=Local\VoIceChangeManager_SingleInstance

[Languages]
Name: "russian"; MessagesFile: "compiler:Languages\Russian.isl"

[Types]
Name: "full"; Description: "Полная установка (программа + базовые нейросети RVC)"
Name: "compact"; Description: "Лёгкая установка (только программа и 6 встроенных голосов)"
Name: "custom"; Description: "Выборочная установка"; Flags: iscustom

[Components]
Name: "core"; Description: "VoIceChange Manager и 6 встроенных голосов (обязательно)"; Types: full compact custom; Flags: fixed
Name: "base_models"; Description: "Базовые нейросети RVC (ContentVec + RMVPE) для реалистичных голосов"; Types: full
Name: "converter_scripts"; Description: "Скрипты опционального конвертера (.pth -> .onnx)"; Types: custom

[Tasks]
Name: "desktopicon"; Description: "Создать ярлык на Рабочем столе"; GroupDescription: "Дополнительные значки:"

[Files]
Source: "..\..\dist\staging\installer_files\app\vc-ui.exe"; DestDir: "{app}"; Components: core; Flags: ignoreversion
Source: "..\..\dist\staging\installer_files\app\*.dll"; DestDir: "{app}"; Components: core; Flags: ignoreversion skipifsourcedoesntexist
Source: "..\..\dist\staging\installer_files\app\LICENSE"; DestDir: "{app}"; Components: core; Flags: ignoreversion
Source: "..\..\dist\staging\installer_files\app\TERMS_OF_USE.md"; DestDir: "{app}"; Components: core; Flags: ignoreversion skipifsourcedoesntexist
Source: "..\..\dist\staging\installer_files\app\THIRD_PARTY_NOTICES.md"; DestDir: "{app}"; Components: core; Flags: ignoreversion
Source: "..\..\dist\staging\installer_files\app\README.md"; DestDir: "{app}"; Components: core; Flags: ignoreversion
Source: "..\..\dist\staging\installer_files\app\catalog\voices_catalog.json"; DestDir: "{app}\catalog"; Components: core; Flags: ignoreversion
Source: "..\..\dist\staging\installer_files\app\models\base\*"; DestDir: "{localappdata}\VoIceChange\models\base"; Components: base_models; Flags: ignoreversion recursesubdirs createallsubdirs skipifsourcedoesntexist
Source: "..\..\dist\staging\installer_files\app\tools\rvc-converter\*"; DestDir: "{localappdata}\VoIceChange\tools\rvc-converter"; Components: converter_scripts; Flags: ignoreversion skipifsourcedoesntexist
Source: "Uninstall-VoIceChange.ps1"; DestDir: "{app}"; Components: core; Flags: ignoreversion skipifsourcedoesntexist

[Icons]
Name: "{group}\VoIceChange Manager"; Filename: "{app}\{#MyAppExeName}"; WorkingDir: "{app}"
Name: "{group}\Удалить VoIceChange"; Filename: "{uninstallexe}"
Name: "{autodesktop}\VoIceChange"; Filename: "{app}\{#MyAppExeName}"; WorkingDir: "{app}"; Tasks: desktopicon

[Run]
Filename: "{app}\{#MyAppExeName}"; WorkingDir: "{app}"; Description: "Запустить VoIceChange Manager"; Flags: nowait postinstall skipifsilent

[Code]
procedure RestoreWindowsMicIfPresent();
var
  ExePath: String;
  ResultCode: Integer;
begin
  ExePath := ExpandConstant('{app}\{#MyAppExeName}');
  if FileExists(ExePath) then
  begin
    Exec(ExePath, '--restore-mic', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  end;
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  RestoreWindowsMicIfPresent();
  Result := '';
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  ResultCode: Integer;
  DataDir: String;
begin
  if CurUninstallStep = usUninstall then
  begin
    RestoreWindowsMicIfPresent();
    if FileExists(ExpandConstant('{app}\Uninstall-VoIceChange.ps1')) and (MsgBox(
      'Хотите сохранить личные данные (записанные тестовые образцы голоса, скачанные модели и настройки) в папку «Документы» перед удалением?',
      mbConfirmation, MB_YESNO
    ) = IDYES) then
    begin
      if DirExists(ExpandConstant('{app}\config')) then
        DataDir := ExpandConstant('{app}')
      else
        DataDir := ExpandConstant('{localappdata}\VoIceChange');
      Exec(
        'powershell.exe',
        '-NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File "' + ExpandConstant('{app}\Uninstall-VoIceChange.ps1') + '" -InstallDir "' + DataDir + '" -BackupOnly',
        '', SW_HIDE, ewWaitUntilTerminated, ResultCode
      );
    end;
  end;
end;