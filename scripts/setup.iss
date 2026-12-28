; Легкий інсталятор: сама програма всередині, вибрані модулі завантажуються під час встановлення.
; Збирає scripts/package.ps1, який передає Version, Stage, Output, Naps2Url, Naps2Hash, KepUrl
; та адреси й суми модуля пошуку за змістом: RuntimeUrl, RuntimeHash, ModelUrl, ModelHash, VocabularyUrl, VocabularyHash.
; Встановлення лише для поточного користувача: інакше програма не змогла б оновлювати себе без адміністратора.

#define Exe "pdf_workstation.exe"

[Setup]
AppId={{C727615A-9987-413A-A631-F42DCAD71B4C}
AppName={cm:AppName}
AppVersion={#Version}
AppVerName={cm:AppName}
AppPublisherURL=https://github.com/alex-kondr/pdf_reader_project
VersionInfoVersion={#Version}
VersionInfoDescription=PDF Майстерня - встановлення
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
UninstallDisplayName={cm:AppName}
; В Україні Windows часто стоїть іншою мовою, а регіональний формат - український.
LanguageDetectionMethod=locale
ShowLanguageDialog=yes
Compression=lzma2/max
SolidCompression=yes
OutputDir={#Output}
OutputBaseFilename=PDF-Maisternia-Setup

[Languages]
Name: "uk"; MessagesFile: "compiler:Languages\Ukrainian.isl"
Name: "en"; MessagesFile: "compiler:Default.isl"

[Messages]
uk.WelcomeLabel2=Робоче місце для документів: перегляд, сканування, штампи, КЕП, друк.%n%nДалі можна вибрати, які модулі встановити. Права адміністратора для самої програми не потрібні.
en.WelcomeLabel2=A workplace for documents: viewing, scanning, stamps, e-signatures, printing.%n%nNext you can choose which modules to install. The program itself does not need administrator rights.

[CustomMessages]
uk.AppName=PDF Майстерня
en.AppName=PDF Workstation
uk.TypeCustom=Вибір модулів
en.TypeCustom=Choice of modules
uk.CompMain=%1: перегляд, редагування, OCR, штампи, друк, стиснення
en.CompMain=%1: viewing, editing, OCR, stamps, printing, compression
uk.CompScan=Модуль сканування NAPS2: TWAIN, двостороннє й мережеве сканування (завантажиться 67 МБ)
en.CompScan=NAPS2 scanning module: TWAIN, two-sided and network scanning (67 MB download)
uk.CompKep=Підпис КЕП: програма «ІІТ Користувач ЦСК-1» (завантажиться 13 МБ, потрібен адміністратор)
en.CompKep=Ukrainian e-signatures: the “ІІТ Користувач ЦСК-1” program (13 MB download, needs administrator rights)
uk.CompContext=Пошук за змістом: знаходить потрібне місце, навіть якщо слова інші (завантажиться 140 МБ)
en.CompContext=Search by meaning: finds the right place even if the words differ (140 MB download)
uk.TaskDefault=PDF-переглядач за замовчуванням (наприкінці Windows попросить підтвердити вибір)
en.TaskDefault=Default PDF viewer (at the end Windows will ask you to confirm the choice)
uk.TaskDesktop=Ярлик на робочому столі
en.TaskDesktop=Desktop shortcut
uk.TaskTypes=Додати до «Відкрити за допомогою» для файлів .pdf, .p7s і .asice
en.TaskTypes=Add to “Open with” for .pdf, .p7s and .asice files
uk.RunTypes=Реєстрація типів файлів...
en.RunTypes=Registering file types...
uk.RunApp=Запустити %1
en.RunApp=Start %1
uk.DownTitle=Завантаження модулів
en.DownTitle=Downloading modules
uk.DownText=Завантажуються лише вибрані модулі. Їх можна додати й пізніше в налаштуваннях програми.
en.DownText=Only the selected modules are downloaded. You can also add them later in the program settings.
uk.NotDownloaded=%1: не завантажено. Програму буде встановлено без цього.%nПізніше: «Налаштування» → «Додаткові модулі».
en.NotDownloaded=%1: not downloaded. The program will be installed without it.%nLater: “Settings” → “Additional modules”.
uk.ModContext=Модуль пошуку за змістом
en.ModContext=Module for search by meaning
uk.ModScan=Модуль сканування
en.ModScan=Scanning module
uk.ModKep=Програму ІІТ для підпису КЕП
en.ModKep=IIT program for e-signatures
uk.Again=Спробувати ще раз можна в програмі: «Налаштування» → «Додаткові модулі».
en.Again=You can try again in the program: “Settings” → “Additional modules”.
uk.InstScan=Встановлення модуля сканування...
en.InstScan=Installing the scanning module...
uk.NoScan=Модуль сканування не встановлено.
en.NoScan=The scanning module was not installed.
uk.InstContext=Встановлення модуля пошуку за змістом...
en.InstContext=Installing the module for search by meaning...
uk.NoContext=Модуль пошуку за змістом не встановлено.
en.NoContext=The module for search by meaning was not installed.
uk.InstKep=Завершіть встановлення у вікні ІІТ...
en.InstKep=Finish the installation in the IIT window...
uk.NoKep=Програму ІІТ не встановлено.
en.NoKep=The IIT program was not installed.
uk.Steps11=1. Натисніть рядок під написом «.pdf».%n2. Виберіть «%1» і підтвердьте.
en.Steps11=1. Click the line under “.pdf”.%n2. Choose “%1” and confirm.
uk.Steps10=1. Унизу натисніть «Вибрати стандартні програми за типом файлу».%n2. Знайдіть «.pdf», натисніть програму поруч і виберіть «%1».
en.Steps10=1. At the bottom click “Choose default apps by file type”.%n2. Find “.pdf”, click the program next to it and choose “%1”.
uk.DefaultFinish=Програму встановлено. Щоб PDF відкривалися в ній, у налаштуваннях Windows:
en.DefaultFinish=The program is installed. To open PDF files with it, in the Windows settings:
uk.DefaultLast=Залишився один крок: Windows дозволяє вибрати програму для PDF лише вам.
en.DefaultLast=One step left: Windows lets only you choose the program for PDF files.
uk.DefaultOpen=Зараз відкриються налаштування Windows.
en.DefaultOpen=The Windows settings will open now.
uk.DelAsk=Видалити також ваші налаштування, шаблони штампів і сертифікати?
en.DelAsk=Delete your settings, stamp templates and certificates as well?
uk.DelKeep=Якщо плануєте встановити програму знову, залиште їх.
en.DelKeep=If you plan to install the program again, keep them.

[Types]
Name: "custom"; Description: "{cm:TypeCustom}"; Flags: iscustom

[Components]
Name: "main"; Description: "{cm:CompMain,{cm:AppName}}"; Types: custom; Flags: fixed
Name: "scan"; Description: "{cm:CompScan}"; Types: custom; ExtraDiskSpaceRequired: 180000000
Name: "kep"; Description: "{cm:CompKep}"; Types: custom; ExtraDiskSpaceRequired: 40000000
Name: "context"; Description: "{cm:CompContext}"; Types: custom; ExtraDiskSpaceRequired: 150000000

[Tasks]
Name: "default"; Description: "{cm:TaskDefault}"
Name: "desktop"; Description: "{cm:TaskDesktop}"
Name: "types"; Description: "{cm:TaskTypes}"

[Files]
Source: "{#Stage}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs

[Icons]
Name: "{userprograms}\{cm:AppName}"; Filename: "{app}\{#Exe}"
Name: "{userdesktop}\{cm:AppName}"; Filename: "{app}\{#Exe}"; Tasks: desktop

[INI]
; Мова для першого запуску програми.
Filename: "{app}\language.ini"; Section: "app"; Key: "language"; String: "{language}"

[Run]
Filename: "{app}\{#Exe}"; Parameters: "--register"; Tasks: types or default; StatusMsg: "{cm:RunTypes}"
; Після встановлення поверх старої версії ярлики показували б попередній значок.
Filename: "{app}\{#Exe}"; Parameters: "--refresh-icons"
Filename: "{app}\{#Exe}"; Description: "{cm:RunApp,{cm:AppName}}"; Flags: postinstall nowait skipifsilent

[UninstallRun]
Filename: "{app}\{#Exe}"; Parameters: "--unregister"; RunOnceId: "unregister"

[UninstallDelete]
; Сліди автооновлення поруч із програмою.
Type: files; Name: "{app}\*.update-old"
Type: files; Name: "{app}\*.dll"
Type: files; Name: "{app}\{#Exe}"
Type: files; Name: "{app}\kep_helper.exe"
Type: files; Name: "{app}\language.ini"

[Code]
var
  Downloads: TDownloadWizardPage;
  ScanFile, KepFile, ContextDir: String;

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

function HasContext: Boolean;
begin
  Result := FileExists(UserDir + '\context\minilm-1\model.onnx');
end;

procedure InitializeWizard;
begin
  Downloads := CreateDownloadPage(CustomMessage('DownTitle'), CustomMessage('DownText'), nil);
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
      SuppressibleMsgBox(FmtMessage(CustomMessage('NotDownloaded'), [Title]) + #13#10#13#10 + GetExceptionMessage, mbInformation, MB_OK, IDOK);
    end;
  finally
    Downloads.Hide;
  end;
end;

{ Модуль пошуку за змістом складається з трьох файлів. Порожній рядок - якогось із них немає. }
function DownloadContext: String;
var
  Title, Loaded: String;
begin
  Result := '';
  Title := CustomMessage('ModContext');
  Loaded := Download('{#RuntimeUrl}', 'runtime.zip', '{#RuntimeHash}', Title);
  if Loaded <> '' then
    Loaded := Download('{#ModelUrl}', 'model.onnx', '{#ModelHash}', Title);
  if Loaded <> '' then
    Loaded := Download('{#VocabularyUrl}', 'tokenizer.json', '{#VocabularyHash}', Title);
  if Loaded <> '' then
    Result := ExpandConstant('{tmp}');
end;

function NextButtonClick(Page: Integer): Boolean;
begin
  Result := True;
  if Page <> wpReady then
    Exit;
  if WizardIsComponentSelected('scan') and not HasScan then
    ScanFile := Download('{#Naps2Url}', 'naps2.zip', '{#Naps2Hash}', CustomMessage('ModScan'));
  if WizardIsComponentSelected('kep') and not HasKep then
    KepFile := Download('{#KepUrl}', 'EUInstall.exe', '', CustomMessage('ModKep'));
  if WizardIsComponentSelected('context') and not HasContext then
    ContextDir := DownloadContext;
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
    SuppressibleMsgBox(Failed + #13#10 + CustomMessage('Again'), mbInformation, MB_OK, IDOK);
  end;
end;

procedure CurStepChanged(Step: TSetupStep);
begin
  if Step <> ssPostInstall then
    Exit;
  AddModule('--install-scan-module', ScanFile, CustomMessage('InstScan'), CustomMessage('NoScan'));
  AddModule('--install-context-module', ContextDir, CustomMessage('InstContext'), CustomMessage('NoContext'));
  AddModule('--install-kep', KepFile, CustomMessage('InstKep'), CustomMessage('NoKep'));
end;

function IsDefault: Boolean;
var
  Key, Id: String;
begin
  Key := 'Software\Microsoft\Windows\CurrentVersion\Explorer\FileExts\.pdf\';
  Result := (RegQueryStringValue(HKCU, Key + 'UserChoiceLatest\ProgId', 'ProgId', Id) or
    RegQueryStringValue(HKCU, Key + 'UserChoice', 'ProgId', Id)) and (Id = 'PdfWorkstation.Pdf');
end;

{ Типову програму Windows дозволяє змінити лише самому користувачу, тому показуємо йому потрібну сторінку. }
procedure CurPageChanged(Page: Integer);
var
  Steps: String;
  Code: Integer;
begin
  if (Page <> wpFinished) or WizardSilent or not WizardIsTaskSelected('default') or IsDefault then
    Exit;
  if GetWindowsVersion >= $0A0055F0 then { Windows 11 }
    Steps := CustomMessage('Steps11')
  else
    Steps := CustomMessage('Steps10');
  Steps := FmtMessage(Steps, [CustomMessage('AppName')]);
  WizardForm.FinishedLabel.Caption := CustomMessage('DefaultFinish') + #13#10#13#10 + Steps;
  MsgBox(CustomMessage('DefaultLast') + #13#10#13#10 +
    CustomMessage('DefaultOpen') + #13#10 + Steps, mbInformation, MB_OK);
  ShellExec('open', 'ms-settings:defaultapps?registeredAppUser=PdfWorkstation', '', '', SW_SHOWNORMAL, ewNoWait, Code);
end;

procedure CurUninstallStepChanged(Step: TUninstallStep);
begin
  if Step <> usPostUninstall then
    Exit;
  DelTree(UserDir + '\scan_worker', True, True, True);
  DelTree(UserDir + '\updates', True, True, True);
  DelTree(UserDir + '\context', True, True, True);
  DelTree(UserDir + '\text', True, True, True);
  if DirExists(UserDir) and (SuppressibleMsgBox(CustomMessage('DelAsk') + #13#10 +
    CustomMessage('DelKeep'), mbConfirmation, MB_YESNO or MB_DEFBUTTON2, IDNO) = IDYES) then
    DelTree(UserDir, True, True, True);
end;
