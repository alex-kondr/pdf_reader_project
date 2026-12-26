; Легкий інсталятор: сама програма всередині, вибрані модулі завантажуються під час встановлення.
; Збирає scripts/package.ps1, який передає Version, Stage, Output, Naps2Url, Naps2Hash, KepUrl.
; Встановлення лише для поточного користувача: інакше програма не змогла б оновлювати себе без адміністратора.

#define AppName "PDF Майстерня"
#define Exe "pdf_workstation.exe"

[Setup]
AppId={{C727615A-9987-413A-A631-F42DCAD71B4C}
AppName={#AppName}
AppVersion={#Version}
AppVerName={#AppName}
AppPublisherURL=https://github.com/alex-kondr/pdf_reader_project
VersionInfoVersion={#Version}
VersionInfoDescription={#AppName} - встановлення
DefaultDirName={localappdata}\Programs\PdfWorkstation
DisableDirPage=yes
DisableProgramGroupPage=yes
DisableWelcomePage=no
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
CloseApplications=yes
RestartApplications=no
WizardStyle=modern dynamic
SetupIconFile=..\assets\icon.ico
UninstallDisplayIcon={app}\{#Exe}
UninstallDisplayName={#AppName}
Compression=lzma2/max
SolidCompression=yes
OutputDir={#Output}
OutputBaseFilename=PDF-Maisternia-Setup

[Languages]
Name: "uk"; MessagesFile: "compiler:Languages\Ukrainian.isl"

[Messages]
uk.WelcomeLabel2=Робоче місце для документів: перегляд, сканування, штампи, КЕП, друк.%n%nДалі можна вибрати, які модулі встановити. Права адміністратора для самої програми не потрібні.

[Types]
Name: "custom"; Description: "Вибір модулів"; Flags: iscustom

[Components]
Name: "main"; Description: "{#AppName}: перегляд, редагування, OCR, штампи, друк, стиснення"; Types: custom; Flags: fixed
Name: "scan"; Description: "Модуль сканування NAPS2: TWAIN, двостороннє й мережеве сканування (завантажиться 67 МБ)"; Types: custom; ExtraDiskSpaceRequired: 180000000
Name: "kep"; Description: "Підпис КЕП: програма «ІІТ Користувач ЦСК-1» (завантажиться 13 МБ, потрібен адміністратор)"; Types: custom; ExtraDiskSpaceRequired: 40000000

[Tasks]
Name: "desktop"; Description: "Ярлик на робочому столі"
Name: "types"; Description: "Додати до «Відкрити за допомогою» для файлів .pdf, .p7s і .asice"

[Files]
Source: "{#Stage}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs

[Icons]
Name: "{userprograms}\{#AppName}"; Filename: "{app}\{#Exe}"
Name: "{userdesktop}\{#AppName}"; Filename: "{app}\{#Exe}"; Tasks: desktop

[Run]
Filename: "{app}\{#Exe}"; Parameters: "--register"; Tasks: types; StatusMsg: "Реєстрація типів файлів..."
Filename: "{app}\{#Exe}"; Description: "Запустити {#AppName}"; Flags: postinstall nowait skipifsilent

[UninstallRun]
Filename: "{app}\{#Exe}"; Parameters: "--unregister"; RunOnceId: "unregister"

[UninstallDelete]
; Сліди автооновлення поруч із програмою.
Type: files; Name: "{app}\*.update-old"
Type: files; Name: "{app}\*.dll"
Type: files; Name: "{app}\{#Exe}"
Type: files; Name: "{app}\kep_helper.exe"

[Code]
var
  Downloads: TDownloadWizardPage;
  ScanFile, KepFile: String;

{ Та сама папка, що й у програми, разом із перевизначенням для перевірок. }
function UserDir: String;
begin
  Result := GetEnv('PDF_WORKSTATION_USER_DIR');
  if Result = '' then
    Result := ExpandConstant('{userappdata}\PdfWorkstation');
end;

function HasKep: Boolean;
begin
  Result := FileExists(ExpandConstant('{commonpf32}\Institute of Informational Technologies\Certificate Authority-1.3\End User\EUSignCP.dll'));
end;

function HasScan: Boolean;
begin
  Result := FileExists(UserDir + '\scan_worker\naps2-{#Naps2Version}\App\NAPS2.Console.exe');
end;

procedure InitializeWizard;
begin
  Downloads := CreateDownloadPage('Завантаження модулів', 'Завантажуються лише вибрані модулі. Їх можна додати й пізніше в налаштуваннях програми.', nil);
end;

{ Без модуля програма працює, тож збій завантаження не скасовує встановлення. }
function Download(const Url, Name, Hash, Title: String): String;
begin
  Result := '';
  Downloads.Clear;
  Downloads.Add(Url, Name, Hash);
  Downloads.Show;
  try
    try
      Downloads.Download;
      Result := ExpandConstant('{tmp}\') + Name;
    except
      Log(GetExceptionMessage);
      SuppressibleMsgBox(Title + ' не завантажено. Програму буде встановлено без нього.' + #13#10 +
        'Пізніше: «Налаштування» → «Додаткові модулі».' + #13#10#13#10 + GetExceptionMessage, mbInformation, MB_OK, IDOK);
    end;
  finally
    Downloads.Hide;
  end;
end;

function NextButtonClick(Page: Integer): Boolean;
begin
  Result := True;
  if Page <> wpReady then
    Exit;
  if WizardIsComponentSelected('scan') and not HasScan then
    ScanFile := Download('{#Naps2Url}', 'naps2.zip', '{#Naps2Hash}', 'Модуль сканування');
  if WizardIsComponentSelected('kep') and not HasKep then
    KepFile := Download('{#KepUrl}', 'EUInstall.exe', '', 'Програму ІІТ для підпису КЕП');
end;

{ Контрольну суму архіву й цифровий підпис ІІТ перевіряє сама програма. }
procedure AddModule(const Parameter, FileName, Status, Failed: String);
var
  Code: Integer;
begin
  if FileName = '' then
    Exit;
  WizardForm.StatusLabel.Caption := Status;
  WizardForm.StatusLabel.Update;
  if not Exec(ExpandConstant('{app}\{#Exe}'), Parameter + ' "' + FileName + '"', '', SW_SHOWNORMAL, ewWaitUntilTerminated, Code) or (Code <> 0) then
  begin
    Log(Failed);
    SuppressibleMsgBox(Failed + #13#10 + 'Спробувати ще раз можна в програмі: «Налаштування» → «Додаткові модулі».', mbInformation, MB_OK, IDOK);
  end;
end;

procedure CurStepChanged(Step: TSetupStep);
begin
  if Step <> ssPostInstall then
    Exit;
  AddModule('--install-scan-module', ScanFile, 'Встановлення модуля сканування...', 'Модуль сканування не встановлено.');
  AddModule('--install-kep', KepFile, 'Завершіть встановлення у вікні ІІТ...', 'Програму ІІТ не встановлено.');
end;

procedure CurUninstallStepChanged(Step: TUninstallStep);
begin
  if Step <> usPostUninstall then
    Exit;
  DelTree(UserDir + '\scan_worker', True, True, True);
  DelTree(UserDir + '\updates', True, True, True);
  if DirExists(UserDir) and (SuppressibleMsgBox('Видалити також ваші налаштування, шаблони штампів і сертифікати?' + #13#10 +
    'Якщо плануєте встановити програму знову, залиште їх.', mbConfirmation, MB_YESNO or MB_DEFBUTTON2, IDNO) = IDYES) then
    DelTree(UserDir, True, True, True);
end;
