; Windows のインストーラ（Inno Setup 6、#96）。
;
; - 管理者権限なしで、自分のアカウントだけに入れる（%LOCALAPPDATA%\Programs\crypto-analyzer）。
; - スタートメニューに「crypto-analyzer」を登録する（デスクトップは選んだときだけ）。起動するのは
;   コンソールを出さないアプリの入り口（crypto-analyzer-app.exe）。コマンドの crypto-analyzer.exe も入れる。
; - データベースと実行設定ファイルはアプリが「ドキュメント\crypto-analyzer」に作る。インストーラは
;   そこに触れないので、アンインストールしてもデータは残る。
;
; ビルド（.github/workflows/release.yml から）:
;   ISCC.exe /DAppVersion=0.1.0 /DSourceDir=<実行ファイルのフォルダー> /DOutputDir=<出力先> installer\crypto-analyzer.iss

#ifndef AppVersion
  #define AppVersion "0.0.0"
#endif
#ifndef SourceDir
  #define SourceDir "..\target\release"
#endif
#ifndef OutputDir
  #define OutputDir "..\dist"
#endif

[Setup]
; アップグレードとアンインストールで同じアプリと分かるための識別子（変えない）
AppId={{5B0F6C3E-7D2A-4C84-9B1E-3A6E2D9F4C71}
AppName=crypto-analyzer
AppVersion={#AppVersion}
AppVerName=crypto-analyzer {#AppVersion}
AppPublisher=crypto-analyzer
DefaultDirName={autopf}\crypto-analyzer
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir={#OutputDir}
OutputBaseFilename=crypto-analyzer-setup-v{#AppVersion}
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
SetupIconFile=..\assets\icon.ico
UninstallDisplayIcon={app}\crypto-analyzer-app.exe
UninstallDisplayName=crypto-analyzer
; 動いている操作画面は、入れ替える前に [Code] で終了する（窓のないアプリは CloseApplications では閉じられない、#166）。
; ほかに使っているプログラム（コマンドの crypto-analyzer.exe など）は、Windows の仕組みで閉じるよう案内する
CloseApplications=yes
RestartApplications=no

[Languages]
Name: "japanese"; MessagesFile: "compiler:Languages\Japanese.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "{#SourceDir}\crypto-analyzer-app.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\crypto-analyzer.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\docs\ui-guide.md"; DestDir: "{app}"; Flags: ignoreversion
; ライセンス（本ツールと、外部の部品の一覧。一覧はリリースのワークフローで作る、#98）
Source: "..\LICENSE-MIT"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE-APACHE"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\THIRD_PARTY_LICENSES.txt"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\crypto-analyzer"; Filename: "{app}\crypto-analyzer-app.exe"; Comment: "操作画面をブラウザで開きます"
Name: "{autodesktop}\crypto-analyzer"; Filename: "{app}\crypto-analyzer-app.exe"; Comment: "操作画面をブラウザで開きます"; Tasks: desktopicon

[Run]
Filename: "{app}\crypto-analyzer-app.exe"; Description: "{cm:LaunchProgram,crypto-analyzer}"; Flags: nowait postinstall skipifsilent

[Code]
const
  AppExe = 'crypto-analyzer-app.exe';
  BusyMessage = 'crypto-analyzer がバックテストを動かしています。' + #13#10 + '終わってから、もう一度実行してください。';
  RunningMessage = '動いている crypto-analyzer を終了できませんでした。' + #13#10 + '操作画面の左の列の下にある「終了」を押してから、もう一度実行してください。';

{ 動いている操作画面を、画面の「終了」と同じ処理で止める。止められなければ理由を返す（#166） }
function QuitRunning(const Exe: String): String;
var
  Code: Integer;
begin
  Result := '';
  if not Exec(Exe, '--quit', '', SW_HIDE, ewWaitUntilTerminated, Code) then
    Code := 1;
  if Code = 2 then
    Result := BusyMessage
  else if Code <> 0 then
    Result := RunningMessage;
end;

{ 実行ファイルが使われていないか（動いている間は書き込みで開けない） }
function IsFree(const FileName: String): Boolean;
var
  S: TFileStream;
begin
  Result := True;
  if not FileExists(FileName) then
    Exit;
  try
    S := TFileStream.Create(FileName, fmOpenReadWrite or fmShareDenyNone);
    S.Free;
  except
    Result := False;
  end;
end;

{ 止めた後、プロセスが終わるまで少し待つ }
function WaitFree(const FileName: String): Boolean;
var
  I: Integer;
begin
  Result := IsFree(FileName);
  for I := 1 to 50 do
  begin
    if Result then
      Exit;
    Sleep(100);
    Result := IsFree(FileName);
  end;
end;

{ 前の版は --quit を知らない（付けても起動してしまう）ので、新しい版の実行ファイルで止める }
function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  Result := '';
  if IsFree(ExpandConstant('{app}\') + AppExe) then
    Exit;
  ExtractTemporaryFile(AppExe);
  Result := QuitRunning(ExpandConstant('{tmp}\') + AppExe);
  if (Result = '') and not WaitFree(ExpandConstant('{app}\') + AppExe) then
    Result := RunningMessage;
end;

function InitializeUninstall(): Boolean;
var
  Exe, Reason: String;
begin
  Result := True;
  Exe := ExpandConstant('{app}\') + AppExe;
  if IsFree(Exe) then
    Exit;
  Reason := QuitRunning(Exe);
  { 今動かした --quit のプロセスが手放すのも待つ }
  if (Reason = '') and not WaitFree(Exe) then
    Reason := RunningMessage;
  if Reason <> '' then
  begin
    SuppressibleMsgBox(Reason, mbError, MB_OK, IDOK);
    Result := False;
  end;
end;
