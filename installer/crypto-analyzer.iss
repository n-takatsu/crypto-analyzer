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
; 動いている操作画面は、入れ替える前に閉じるよう案内する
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
