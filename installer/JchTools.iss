; JchTools 安装脚本（Inno Setup 6，CONTRACT P-05/E-04）
; 交付形态：安装到当前用户目录（免管理员/UAC）+ 桌面快捷方式（默认创建）
; + 开始菜单入口 + 控制面板卸载项；不要求代码签名、不公开分发。
; 用法：ISCC.exe /DVersion=<主程序版本> /DPackageSuffix=<版本-时间戳> /DSourceDir=<安装源目录> /DOutputDir=<输出目录> installer\JchTools.iss
; SourceDir 指向 package-windows.ps1 组装好的安装源目录（含 EXE 与许可证材料）。

#ifndef SourceDir
#error "需要 /DSourceDir=<安装源目录>（package-windows.ps1 组装的目录）"
#endif
#ifndef OutputDir
#error "需要 /DOutputDir=<输出目录>"
#endif
#ifndef Version
#error "需要 /DVersion=<主程序版本>"
#endif
#ifndef PackageSuffix
#error "需要 /DPackageSuffix=<版本-时间戳>"
#endif
#if !FileExists(SourceDir + "\jchocr.exe")
#error "SourceDir 必须包含本次 Cargo 构建的 jchocr.exe"
#endif
#if !FileExists(SourceDir + "\xberg\xberg.exe") || !FileExists(SourceDir + "\xberg\jchtools-xberg-release.json")
#error "SourceDir 必须包含已校验的 Xberg 基础运行资产与来源记录"
#endif
#define PayloadExclude "jchocr.exe"
; P3-29：真实安装/卸载回归专用预处理隔离；普通构建完全保留生产目标。
#ifdef ReviewRemediationRoot
#ifndef ReviewRemediationAppId
#error "隔离安装回归必须同时提供随机 ReviewRemediationAppId"
#endif
#endif
#ifdef ReviewRemediationRoot
#define InstallLocationKey "Software\JchTools-Review-" + ReviewRemediationAppId
#define SnapRunKey InstallLocationKey
#define SnapApprovalKey InstallLocationKey + "\StartupApproved"
#define UpdateAppIdKey InstallLocationKey + "\AppUserModelId\JchTools.Update"
#define UpdateProtocolKey InstallLocationKey + "\jchtools-update"
#define UninstallKey "Software\Microsoft\Windows\CurrentVersion\Uninstall\" + ReviewRemediationAppId + "_is1"
#else
#define InstallLocationKey "Software\JchTools"
#define SnapRunKey "Software\Microsoft\Windows\CurrentVersion\Run"
#define SnapApprovalKey "Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run"
#define UpdateAppIdKey "Software\Classes\AppUserModelId\JchTools.Update"
#define UpdateProtocolKey "Software\Classes\jchtools-update"
#define UninstallKey "Software\Microsoft\Windows\CurrentVersion\Uninstall\{6F4A2B9C-8D3E-4C71-9A5B-0E2D7C8F1A34}_is1"
#endif

[Setup]
#ifdef ReviewRemediationRoot
AppId={#ReviewRemediationAppId}
#else
AppId={{6F4A2B9C-8D3E-4C71-9A5B-0E2D7C8F1A34}
#endif
AppName=秒启工具箱
AppVersion={#Version}
AppPublisher=秒启工具箱
VersionInfoDescription=秒启工具箱安装程序
VersionInfoProductName=秒启工具箱
#ifdef ReviewRemediationRoot
DefaultDirName={#ReviewRemediationRoot}\installed
#else
DefaultDirName={localappdata}\Programs\秒启工具箱
#endif
DefaultGroupName=秒启工具箱
UsePreviousGroup=no
; P-05：个人使用，安装到当前用户目录，全程不弹 UAC。
PrivilegesRequired=lowest
DisableProgramGroupPage=yes
; 自行按安装路径关闭旧进程，禁用 Restart Manager 的全局关闭/重启和忽略后继续路径。
CloseApplications=no
RestartApplications=no
SetupLogging=yes
OutputDir={#OutputDir}
OutputBaseFilename=秒启工具箱-安装版-x64-{#PackageSuffix}
; 安装程序文件和向导窗口使用同一品牌图标。
SetupIconFile=..\resources\app.ico
Compression=lzma2/max
SolidCompression=yes
; 同一块布局并行压缩；保持 max/solid 和全部载荷，不降低压缩等级换速度。
; 32 逻辑核实测：8 块线程使用至多约 16 个匹配线程，16 MiB 块避免并行度闲置。
LZMANumBlockThreads=8
LZMABlockSize=16384
WizardStyle=modern
WizardSmallImageFile=wizard-small.bmp
WizardImageFile=wizard-side.bmp
ArchitecturesInstallIn64BitMode=x64compatible
; 卸载时一并清掉用户数据目录（任务库）由用户自行决定：默认保留，仅移除程序文件。
UninstallDisplayIcon={code:ProgramDir}\JchTools.exe

; 简体中文语言文件 vendor 自 Inno Setup 官方仓库（jrsoftware/issrc main 分支
; Files/Languages/ChineseSimplified.isl，适用于 Inno Setup 6.5.0+；来源与
; 许可见 THIRD_PARTY_NOTICES.md）。不同安装来源的 Inno 不一定自带该文件，
; 随仓库分发并按脚本相对路径引用：文件缺失即编译失败（fail-closed）。
[Languages]
Name: "chinesesimplified"; MessagesFile: "ChineseSimplified.isl"

[Messages]
ReadyLabel1=请先保存工作。升级会自动关闭秒启工具箱和相关后台，文件被占用时会尝试另存新版。
ErrorReplacingExistingFile=无法替换文件。请关闭占用该文件的程序后重试。若仍失败，请取消安装，切勿跳过，以免混用新旧版本。%n

[Tasks]
; P-05：桌面快捷方式默认创建（用户可取消勾选）。
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"
Name: "quicklaunchicon"; Description: "添加到快速启动栏"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
; 升级控制器仅从本次 setup 解压到临时目录，不安装第二份 EXE。
; 独特名称防止 ExtractTemporaryFile 匹配到普通安装载荷中的 JchTools.exe。
Source: "{#SourceDir}\JchTools.exe"; DestDir: "{tmp}"; DestName: "JchTools-maintenance.exe"; Flags: dontcopy
; 退出脚本也随整包切换，卸载时从当前生效的程序目录读取。
Source: "close-installed-processes.ps1"; DestDir: "{code:ProgramDir}"; Flags: ignoreversion
; 仅复制本次交付的基础成员；不清空 xberg，不覆盖用户配置或已下载音频资产。
Source: "{#SourceDir}\*"; DestDir: "{code:ProgramDir}"; Excludes: "{#PayloadExclude}"; Flags: ignoreversion recursesubdirs createallsubdirs
; P-01/P-05：同路径覆盖 EXE 时，资源管理器可能继续使用旧图标。每次打包使用独立路径。
Source: "..\resources\app.ico"; DestDir: "{code:ProgramDir}"; DestName: "app-{#PackageSuffix}.ico"; Flags: ignoreversion
; O-33：复制到 Windows 已有的用户 PATH 目录，不修改环境变量，无需重启终端。
#ifdef ReviewRemediationRoot
Source: "{#SourceDir}\jchocr.exe"; DestDir: "{#ReviewRemediationRoot}\WindowsApps"; Flags: ignoreversion; Check: InstallCli
#else
Source: "{#SourceDir}\jchocr.exe"; DestDir: "{localappdata}\Microsoft\WindowsApps"; Flags: ignoreversion; Check: InstallCli
#endif

[Registry]
; WindowsApps 中的独立 jchocr 通过此用户级位置发现同一基础树；不修改 PATH。
; 不使用 uninsdeletevalue：旧安装卸载器不能删掉后来另一安装登记的新位置。
Root: HKCU; Subkey: "{#InstallLocationKey}"; ValueType: string; ValueName: "InstallDir"; ValueData: "{code:ProgramDir}"
; 沿用同名 Run 值，迁移不改 Windows StartupApproved 中用户已设置的状态。
Root: HKCU; Subkey: "{#SnapRunKey}"; ValueType: string; ValueName: "JchToolsSnapOcr"; ValueData: """{code:ProgramDir}\snap-ocr-worker.exe"" --service--autostart"; Check: RegisterSnapAutostart
; 仅卸载仍属于本安装路径的值，不使用无条件的 uninsdeletevalue。
Root: HKCU; Subkey: "{#UpdateAppIdKey}"; ValueType: string; ValueName: "DisplayName"; ValueData: "秒启工具箱"; Check: RegisterUpdateIdentity
Root: HKCU; Subkey: "{#UpdateAppIdKey}"; ValueType: string; ValueName: "IconUri"; ValueData: "{code:ProgramDir}\JchTools.exe"; Check: RegisterUpdateIdentity
Root: HKCU; Subkey: "{#UpdateProtocolKey}"; ValueType: string; ValueData: "URL:秒启工具箱更新"; Check: RegisterUpdateIdentity
Root: HKCU; Subkey: "{#UpdateProtocolKey}"; ValueType: string; ValueName: "URL Protocol"; ValueData: ""; Check: RegisterUpdateIdentity
Root: HKCU; Subkey: "{#UpdateProtocolKey}\shell\open\command"; ValueType: string; ValueData: """{code:ProgramDir}\JchTools.exe"" --update-activation ""%1"""; Check: RegisterUpdateIdentity

#ifndef ReviewRemediationRoot
[Icons]
Name: "{group}\秒启工具箱"; Filename: "{code:ProgramDir}\JchTools.exe"; IconFilename: "{code:ProgramDir}\app-{#PackageSuffix}.ico"
Name: "{group}\卸载秒启工具箱"; Filename: "{uninstallexe}"
Name: "{autodesktop}\秒启工具箱"; Filename: "{code:ProgramDir}\JchTools.exe"; IconFilename: "{code:ProgramDir}\app-{#PackageSuffix}.ico"; Tasks: desktopicon
Name: "{userappdata}\Microsoft\Internet Explorer\Quick Launch\秒启工具箱"; Filename: "{code:ProgramDir}\JchTools.exe"; IconFilename: "{code:ProgramDir}\app-{#PackageSuffix}.ico"; Tasks: quicklaunchicon

#endif
[Run]
Filename: "{code:ProgramDir}\JchTools.exe"; Description: "立即运行秒启工具箱"; Flags: nowait postinstall skipifsilent

[InstallDelete]
; 升级时移除旧版安装目录里的命令副本，只保留已有 PATH 目录中的新入口。
Type: files; Name: "{code:ProgramDir}\jchocr.exe"

[UninstallDelete]
; 仅清理程序自身生成的空壳；用户数据（%LOCALAPPDATA%\JchTools）不动。
Type: filesandordirs; Name: "{code:ProgramDir}\resources\7zip"
Type: files; Name: "{code:ProgramDir}\update-installed"


[Code]
const
  AddFile = 2;
  AddSubdirectory = 4;
  BackupSemantics = $02000000;
  WriteDataAndDelete = $00010002;
  ShareAll = 7;
  OpenExisting = 3;
var
  ActiveDir: String;
  PreviousDir: String;
  ReuseCli: Boolean;
  KeepOldDirectory: Boolean;
  DeniedDirectory: String;
  AppUpdate: Boolean;
  UpdateDiagnosticId: String;
  UpdateDiagnosticResult: String;
  ExistingInstall: Boolean;
  OwnsUpdateIdentity: Boolean;
  StartupConflict: Boolean;
  StartupUnreadable: Boolean;
  MaintenanceFailure: String;
#ifndef ReviewRemediationRoot
  RetirePreviousShortcuts: Boolean;
#endif

// 保持 {app} 和卸载日志的位置稳定。所有程序入口和资源使用同一个目录。
function ProgramDir(Param: String): String;
begin
  Result := ActiveDir;
  if Result = '' then
    Result := ExpandConstant('{app}');
end;

function PreviousProgramDir: String;
var
  Registered: String;
begin
  Result := ExpandConstant('{app}');
  // 只接受当前安装根下由本安装器创建的直接子目录。
  if RegQueryStringValue(HKCU, '{#InstallLocationKey}', 'InstallDir', Registered) and
     (CompareText(ExtractFileDir(Registered), Result) = 0) and
     ((Pos('JchTools-update-', ExtractFileName(Registered)) = 1) or
      (Pos('秒启工具箱-update-', ExtractFileName(Registered)) = 1)) and
     FileExists(Registered + '\JchTools.exe') then
    Result := Registered;
end;

function OpenRegistryKey(Root: Cardinal; Name: String; Options, Access: Cardinal;
  var Key: Cardinal): Integer;
  external 'RegOpenKeyExW@advapi32.dll stdcall';
function QueryRegistryValue(Key: Cardinal; Name: String; Reserved, ValueType,
  Data, DataSize: Cardinal): Integer;
  external 'RegQueryValueExW@advapi32.dll stdcall';
function CloseRegistryKey(Key: Cardinal): Integer;
  external 'RegCloseKey@advapi32.dll stdcall';

// 访问被拒绝不能视为新装缺项，否则可能覆盖无法读取的既有启动项。
function SnapStartupExists(var Exists: Boolean): Boolean;
var
  Key: Cardinal;
  Status: Integer;
begin
  Status := OpenRegistryKey($80000001, '{#SnapRunKey}', 0, 1, Key);
  if Status = 0 then
  begin
    Status := QueryRegistryValue(Key, 'JchToolsSnapOcr', 0, 0, 0, 0);
    CloseRegistryKey(Key);
  end;
  Exists := Status = 0;
  Result := Exists or (Status = 2);
end;

function RegistryKeyMissing(const Name: String): Boolean;
var
  Key: Cardinal;
  Status: Integer;
begin
  Status := OpenRegistryKey($80000001, Name, 0, 1, Key);
  if Status = 0 then
    CloseRegistryKey(Key);
  Result := Status = 2;
end;

function ValueMatches(const Key, Name, Expected: String): Boolean;
var
  Actual: String;
begin
  Result := RegQueryStringValue(HKCU, Key, Name, Actual) and
    (CompareText(Actual, Expected) = 0);
end;

function SnapCommand(const Dir: String): String;
begin
  Result := '"' + Dir + '\snap-ocr-worker.exe" --service--autostart';
end;

function UpdateCommand(const Dir: String): String;
begin
  Result := '"' + Dir + '\JchTools.exe" --update-activation "%1"';
end;

function RegisterSnapAutostart: Boolean;
var
  Exists: Boolean;
begin
  if not SnapStartupExists(Exists) then
  begin
    StartupUnreadable := True;
    Result := False;
    Exit;
  end;
  if Exists then
    Result := (CompareText(PreviousDir, ActiveDir) <> 0) and
      ValueMatches('{#SnapRunKey}', 'JchToolsSnapOcr', SnapCommand(PreviousDir))
  else
    Result := not ExistingInstall;
end;

function RegisterUpdateIdentity: Boolean;
begin
  Result := OwnsUpdateIdentity;
end;

procedure SaveUpdateInstallTime;
var
  Marker, OldMarker: String;
begin
  Marker := ActiveDir + '\update-installed';
  if FileExists(Marker) then
    Exit;
  OldMarker := PreviousDir + '\update-installed';
  if FileExists(OldMarker) then
  begin
    if not CopyFile(OldMarker, Marker, True) then
      RaiseException('无法迁移更新安装时间：' + Marker);
  end
  else if not SaveStringToFile(Marker, '', False) then
    RaiseException('无法保存更新安装时间：' + Marker);
end;

// 安装器只写本轮固定终态回执；应用统一将回执记入默认诊断日志。
procedure SaveUpdateDiagnosticReceipt;
var
  Path: String;
begin
  if AppUpdate and (UpdateDiagnosticId <> '') then
  begin
    Path := AddBackslash(ExtractFileDir(ExpandConstant('{srcexe}'))) +
      'installer-' + UpdateDiagnosticId + '.result';
    if not SaveStringToFile(Path, UpdateDiagnosticResult, False) then
      Log('无法写入应用更新诊断回执。');
  end;
end;

function InitializeSetup: Boolean;
var
  I, J: Integer;
  Arg, Candidate, DiagnosticPrefix: String;
begin
  DiagnosticPrefix := '/JchUpdateDiagnostic=';
  UpdateDiagnosticResult := 'not_started';
  for I := 1 to ParamCount do
  begin
    Arg := ParamStr(I);
    if CompareText(Arg, '/JchUpdate') = 0 then
      AppUpdate := True
    else if Copy(Arg, 1, Length(DiagnosticPrefix)) = DiagnosticPrefix then
    begin
      Candidate := Copy(Arg, Length(DiagnosticPrefix) + 1, 32);
      if Length(Arg) = Length(DiagnosticPrefix) + 32 then
      begin
        J := 1;
        while (J <= Length(Candidate)) and
          (Pos(Copy(Candidate, J, 1), '0123456789abcdef') > 0) do
          J := J + 1;
        if J = 33 then
          UpdateDiagnosticId := Candidate;
      end;
    end;
  end;
#ifdef ReviewRemediationRoot
  // 隔离回归可静默跑预检；生产应用内更新必须显示安装向导。
  Result := True;
#else
  Result := not (AppUpdate and WizardSilent);
  if not Result then
  begin
    UpdateDiagnosticResult := 'policy_rejected';
    SaveUpdateDiagnosticReceipt;
  end;
#endif
end;

procedure DeinitializeSetup;
begin
  SaveUpdateDiagnosticReceipt;
end;

procedure ObserveUpdateStep(CurStep: TSetupStep);
begin
  case CurStep of
    ssInstall: UpdateDiagnosticResult := 'install_incomplete';
    ssPostInstall: UpdateDiagnosticResult := 'postinstall_incomplete';
    ssDone: UpdateDiagnosticResult := 'completed';
  end;
end;

function InstallCli: Boolean;
begin
  Result := not ReuseCli;
end;

function MaintenancePowerShell: String;
begin
  Result := ExpandConstant('{sysnative}\WindowsPowerShell\v1.0\powershell.exe');
  if not FileExists(Result) then
    Result := ExpandConstant('{sys}\WindowsPowerShell\v1.0\powershell.exe');
end;

procedure CaptureMaintenanceOutput(const Line: String; const Error, FirstLine: Boolean);
begin
  if not Error and (Pos('JCHUPDATE_ERROR:', Line) = 1) then
    MaintenanceFailure := Copy(Line, Length('JCHUPDATE_ERROR:') + 1, Length(Line));
  Log(Line);
end;

function CloseInstalledProcesses(const CliPath: String): String;
var
  Parameters: String;
  ResultCode: Integer;
begin
  Result := '';
  if not FileExists(ExpandConstant('{app}\JchTools.exe')) and not FileExists(ActiveDir + '\JchTools.exe') then
    Exit;
  // 旧版可能忽略 --stop，只运行本次 setup 携带的控制器和退出脚本。
  try
    ExtractTemporaryFile('JchTools-maintenance.exe');
    ExtractTemporaryFile('close-installed-processes.ps1');
    Parameters := '-NoLogo -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "' +
      ExpandConstant('{tmp}\close-installed-processes.ps1') + '" -InstallDirectory "' +
      RemoveBackslashUnlessRoot(ExpandConstant('{app}')) + '" -CliPath "' + CliPath +
      '" -ControllerPath "' + ExpandConstant('{tmp}\JchTools-maintenance.exe') + '"';
    if AppUpdate then
      Parameters := Parameters + ' -AppUpdate';
    MaintenanceFailure := '';
    if ExecAndLogOutput(MaintenancePowerShell, Parameters, ExpandConstant('{tmp}'),
      SW_SHOWNORMAL, ewWaitUntilTerminated, ResultCode, @CaptureMaintenanceOutput) then
    begin
      if ResultCode = 0 then
        Exit;
      if (ResultCode = 10) and not AppUpdate then
      begin
        KeepOldDirectory := True;
        Exit;
      end;
      if MaintenanceFailure <> '' then
        Result := MaintenanceFailure
      else
        Result := Format('关闭旧进程失败（退出码 %d）。请退出秒启工具箱及相关后台后重试。', [ResultCode]);
    end
    else
      Result := '无法启动 Windows PowerShell。' + SysErrorMessage(ResultCode);
  except
    Result := '无法准备升级：' + GetExceptionMessage;
  end;
end;

// Inno Setup 6 的安装器为 32 位。仅打开现有文件，不创建、截断、改属性或标记删除。
function OpenForReplacement(Name: String; Access, Share: Cardinal; Security: Integer;
  Disposition, Attributes: Cardinal; Template: Integer): Integer;
  external 'CreateFileW@kernel32.dll stdcall';
function PayloadAttributes(Name: String): Cardinal;
  external 'GetFileAttributesW@kernel32.dll stdcall';
function ReleaseFileHandle(Handle: Integer): Boolean;
  external 'CloseHandle@kernel32.dll stdcall';

// 单个文件返回 5 也可能是正在运行的映像。仅检查实际需要的目录创建权。
function DirectoryDenied(Dir: String; NeedSubdir: Boolean): Boolean;
var
  Parent: String;
  Access: Cardinal;
  Handle: Integer;
begin
  Result := False;
  if NeedSubdir then
    Access := AddSubdirectory
  else
    Access := AddFile;
  while not DirExists(Dir) do
  begin
    Parent := ExtractFileDir(Dir);
    if (Parent = '') or (Parent = Dir) then
      Exit;
    Dir := Parent;
    Access := AddSubdirectory;
  end;
  Handle := OpenForReplacement(Dir, Access, 7, 0, 3, BackupSemantics, 0);
  if Handle <> -1 then
    ReleaseFileHandle(Handle)
  else
    Result := DLLGetLastError = 5;
  if Result then
    DeniedDirectory := Dir;
end;

function CheckFileAccess(const Path: String; Access: Cardinal): String;
var
  Attempt, Handle, ErrorCode: Integer;
begin
  Result := '';
  // CIM 可能看不到高权限进程，也无法发现其他程序持有的文件句柄。
  for Attempt := 0 to 20 do
  begin
    Handle := OpenForReplacement(Path, Access, ShareAll, 0, OpenExisting, 0, 0);
    if Handle <> -1 then
    begin
      ReleaseFileHandle(Handle);
      if Attempt > 0 then
        Log(Format('文件已释放（重试 %d 次）：%s', [Attempt, Path]));
      Exit;
    end;
    ErrorCode := DLLGetLastError;
    if (ErrorCode = 2) or (ErrorCode = 3) then
      Exit;
    if (ErrorCode <> 5) and (ErrorCode <> 32) and (ErrorCode <> 33) then
      Break;
    if Attempt = 0 then
      Log(Format('等待文件释放（Windows %d）：%s', [ErrorCode, Path]));
    if Attempt < 20 then
      Sleep(250);
  end;
  Result := Format('无法替换 %s（Windows %d：%s）', [Path, ErrorCode, SysErrorMessage(ErrorCode)]);
end;

function CheckPayloadFile(const Path: String): String;
var
  Attributes: Cardinal;
begin
  Result := '';
  // Windows 可允许打开文件却拒绝 DeleteFile。只读、目录或链接均不原地覆盖。
  Attributes := PayloadAttributes(Path);
  if (Attributes <> $FFFFFFFF) and ((Attributes and $411) <> 0) then
  begin
    Result := Format('不可原地替换（属性 %d）：%s', [Attributes, Path]);
    Exit;
  end;
  Result := CheckFileAccess(Path, WriteDataAndDelete);
end;

function CheckUninstallImage(const Path: String): String;
var
  Attributes: Cardinal;
begin
  // 只读旧映像无需写数据权限。仍检查删除共享，不能跳过占用检查。
  Attributes := PayloadAttributes(Path);
  if (Attributes <> $FFFFFFFF) and ((Attributes and $411) = 1) then
    Result := CheckFileAccess(Path, $10000)
  else
    Result := CheckFileAccess(Path, WriteDataAndDelete);
end;

function CheckPayloadDirectory(const Path: String): String;
var
  Parent: String;
begin
  Result := '';
  if DirExists(Path) then
  begin
    if (PayloadAttributes(Path) and $400) <> 0 then
      Result := '不覆盖重解析目录：' + Path
    else if DirectoryDenied(Path, False) then
      Result := '无法写入 ' + DeniedDirectory;
    Exit;
  end;
  if FileExists(Path) then
  begin
    Result := '安装目录被文件占用：' + Path;
    Exit;
  end;
  Parent := ExtractFileDir(Path);
  if DirExists(Parent) and DirectoryDenied(Parent, True) then
    Result := '无法创建目录：' + Path;
end;

// 从 [Files] 的源树生成预检，包括空目录，并与通配符条目一样跳过隐藏和排除项。
#define PayloadHandle
#define FoundEntry
#define PayloadPrefix ""
#sub EmitPayloadCheck
  #define private EntryName FindGetFileName(PayloadHandle)
  #define private RelativeName PayloadPrefix + EntryName
  #if EntryName != "." && EntryName != ".." && EntryName != PayloadExclude
    #if DirExists(AddBackslash(SourceDir) + RelativeName)
    Result := CheckPayloadDirectory(Root + '{#StringChange(RelativeName, "'", "''")}');
    if Result <> '' then Exit;
    #define private ParentPrefix PayloadPrefix
    #define private ParentHandle PayloadHandle
    #expr PayloadPrefix = RelativeName + "\"
    #call EmitPayloadChecks
    #expr PayloadHandle = ParentHandle
    #expr PayloadPrefix = ParentPrefix
    #else
    Result := CheckPayloadFile(Root + '{#StringChange(RelativeName, "'", "''")}');
    if Result <> '' then Exit;
    #endif
  #endif
#endsub
#sub EmitPayloadChecks
  #expr PayloadHandle = FindFirst(AddBackslash(SourceDir) + PayloadPrefix + "*", faAnyFile & ~faHidden)
  #if PayloadHandle
    #for {FoundEntry = 1; FoundEntry; FoundEntry = FindNext(PayloadHandle)} EmitPayloadCheck
    #call FindClose(PayloadHandle)
  #endif
#endsub

// 按编译时的实际安装清单检查，不遍历用户下载的额外资产。
function CheckProgramFiles(const Dir: String): String;
var
  Root: String;
begin
  Result := '';
  if not DirExists(Dir) then
    Exit;
  if DirectoryDenied(Dir, False) then
  begin
    Result := '无法写入 ' + DeniedDirectory;
    Exit;
  end;
  Root := AddBackslash(Dir);
  Log('预检整包目标：' + Root);
  #call EmitPayloadChecks
  Result := CheckPayloadFile(Root + 'app-{#PackageSuffix}.ico');
  if Result = '' then
    Result := CheckPayloadFile(Root + 'close-installed-processes.ps1');
  if Result = '' then
    Result := CheckPayloadFile(Root + 'jchocr.exe');
end;

function SelectProgramDir: String;
var
  Candidate: String;
begin
  if KeepOldDirectory then
    Result := '旧客户端仍在运行，保留原目录。'
  else
    Result := CheckProgramFiles(ActiveDir);
  if (Result = '') or AppUpdate then
    Exit;

  Log(Result);
  // 不在旧目录中逐个跳过文件。新目录在 [Files] 阶段由安装器创建并记入卸载日志。
  if DirectoryDenied(ExpandConstant('{app}'), True) then
    Exit;
  DeniedDirectory := '';
  repeat
    Candidate := ExpandConstant('{app}\秒启工具箱-update-') + IntToStr(Random(1000000000));
  until not DirExists(Candidate) and not FileExists(Candidate);
  ActiveDir := Candidate;
  Log('自动切换完整安装目录：' + ActiveDir);
  Result := '';
end;

function PrepareCli(const CliPath: String): String;
begin
  ReuseCli := False;
  if not FileExists(CliPath) then
  begin
    Result := CheckPayloadFile(CliPath);
    Exit;
  end;
  // WindowsApps 是固定入口。只在逐字节内容一致时免写，绝不忽略版本差异。
  try
    ReuseCli := CompareText(GetSHA256OfFile(CliPath),
      '{#GetSHA256OfFile(SourceDir + "\jchocr.exe")}') = 0;
  except
    Log(GetExceptionMessage);
  end;
  if ReuseCli then
  begin
    Log('WindowsApps 中的 OCR 命令与安装包一致，保留现有文件。');
    Result := '';
  end
  else
    Result := CheckPayloadFile(CliPath);
end;

procedure CurPageChanged(CurPageID: Integer);
begin
  if AppUpdate and (CurPageID = wpReady) then
    WizardForm.PageDescriptionLabel.Caption :=
      '准备更新秒启工具箱。若仍有工作在运行，安装将暂停，请正常退出后重试。';
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  CliPath, RegisteredInstallRoot: String;
  SameInstallRoot, StartupExists: Boolean;
begin
  // 优先依据本 AppId 的卸载项；兼容尚无该位置记录或位置不全的旧版。
  ExistingInstall := RegKeyExists(HKCU, '{#UninstallKey}') or
    RegValueExists(HKCU, '{#InstallLocationKey}', 'InstallDir') or
    FileExists(ExpandConstant('{app}\JchTools.exe'));
  SameInstallRoot := RegQueryStringValue(HKCU, '{#UninstallKey}',
    'InstallLocation', RegisteredInstallRoot) and
    (CompareText(RemoveBackslashUnlessRoot(RegisteredInstallRoot),
      RemoveBackslashUnlessRoot(ExpandConstant('{app}'))) = 0);
#ifndef ReviewRemediationRoot
  RetirePreviousShortcuts := SameInstallRoot;
#endif
#ifdef ReviewRemediationRoot
  CliPath := ExpandConstant('{#ReviewRemediationRoot}\WindowsApps\jchocr.exe');
#else
  CliPath := ExpandConstant('{localappdata}\Microsoft\WindowsApps\jchocr.exe');
#endif
  PreviousDir := PreviousProgramDir;
  ActiveDir := PreviousDir;
  StartupUnreadable := not SnapStartupExists(StartupExists);
  StartupConflict := StartupExists and
    not ValueMatches('{#SnapRunKey}', 'JchToolsSnapOcr', SnapCommand(PreviousDir));
  OwnsUpdateIdentity :=
    (RegistryKeyMissing('{#UpdateProtocolKey}') or
      ValueMatches('{#UpdateProtocolKey}\shell\open\command', '', UpdateCommand(PreviousDir))) and
    (RegistryKeyMissing('{#UpdateAppIdKey}') or
      ValueMatches('{#UpdateAppIdKey}', 'IconUri', PreviousDir + '\JchTools.exe'));
  KeepOldDirectory := False;
  DeniedDirectory := '';
  if AppUpdate and (not SameInstallRoot or not FileExists(PreviousDir + '\JchTools.exe')) then
  begin
    Log('更新目录不匹配：登记=' + RegisteredInstallRoot + '，目标=' +
      ExpandConstant('{app}') + '，程序=' + PreviousDir);
    UpdateDiagnosticResult := 'install_root_mismatch';
    Result := '应用内更新只能升级当前安装；请保留原安装目录后重试。';
  end
  else if DirectoryDenied(ExpandConstant('{app}'), False) then
  begin
    UpdateDiagnosticResult := 'install_directory_denied';
    Result := '无法写入安装目录。';
  end
  else
  begin
    UpdateDiagnosticResult := 'maintenance_failed';
    Result := CloseInstalledProcesses(CliPath);
  end;
  if Result = '' then
  begin
    UpdateDiagnosticResult := 'cli_preparation_failed';
    Result := PrepareCli(CliPath);
    if not ReuseCli and DirectoryDenied(ExtractFileDir(CliPath), False) then
      Result := '无法写入 OCR 命令目录。';
  end;
  if Result = '' then
  begin
    UpdateDiagnosticResult := 'program_directory_failed';
    Result := SelectProgramDir;
  end;
  if Result = '' then
    UpdateDiagnosticResult := 'prepared_but_incomplete';
  if Result <> '' then
  begin
    Log(Result);
    if DeniedDirectory <> '' then
    begin
      Log('目录创建权限不足：' + DeniedDirectory);
      if not IsAdmin then
        Result := '当前账户没有写入权限。请关闭安装窗口，右键点击安装包，选择“以管理员身份运行”。'
      else
        Result := '管理员也无法写入此目录。请联系电脑管理员开放写入权限：' + DeniedDirectory;
    end
    else
      Result := '本次更新未写入。' + #13#10 + Result;
    Result := Result + #13#10'安装日志：' + ExpandConstant('{log}');
  end;
end;

procedure CompletePostInstall;
begin
  SaveUpdateInstallTime;
  if StartupUnreadable then
    SuppressibleMsgBox('无法读取当前用户的登录启动项，未更改登录启动设置。', mbInformation, MB_OK, IDOK)
  else if StartupConflict then
    SuppressibleMsgBox('已有其他副本或程序占用后台登录启动项，已保留原设置。', mbInformation, MB_OK, IDOK);
  if not OwnsUpdateIdentity then
    SuppressibleMsgBox('已有其他副本占用更新通知注册，已保留原设置。仍可在「关于」页手动安装更新。', mbInformation, MB_OK, IDOK);
end;

#ifndef ReviewRemediationRoot
// 仅清理本次升级的无参数旧入口。取消可选入口时，无需创建替代链接。
procedure RetireShortcut(const OldLink, NewLink, OldTarget, NewTarget: String;
  CreateReplacement: Boolean);
var
  Shell, Link, Replacement: Variant;
  Target, ReplacementTarget, Arguments, ReplacementArguments: String;
begin
  if not FileExists(OldLink) then
    Exit;
  try
    Shell := CreateOleObject('WScript.Shell');
    Link := Shell.CreateShortcut(OldLink);
    Target := Link.TargetPath;
    Arguments := Link.Arguments;
    if (CompareText(Target, OldTarget) <> 0) or (Arguments <> '') then
      Exit;
    if CreateReplacement then
    begin
      if not FileExists(NewLink) then
        Exit;
      Replacement := Shell.CreateShortcut(NewLink);
      ReplacementTarget := Replacement.TargetPath;
      ReplacementArguments := Replacement.Arguments;
      if (CompareText(ReplacementTarget, NewTarget) <> 0) or (ReplacementArguments <> '') then
        Exit;
    end;
    if not DeleteFile(OldLink) then
      Log('无法移除旧快捷方式：' + OldLink);
  except
    Log('保留无法验证的快捷方式：' + OldLink);
  end;
end;

const
  SHCNE_UPDATEITEM = $00002000;
  SHCNF_PATHW = $0005;

procedure SHChangeNotify(EventId, Flags: Integer; Path: String; Unused: Integer);
  external 'SHChangeNotify@shell32.dll stdcall';

procedure CurStepChanged(CurStep: TSetupStep);
var
  OldGroup, NewGroup, Desktop, QuickLaunch, OldExe, NewExe: String;
begin
  ObserveUpdateStep(CurStep);
  if CurStep <> ssPostInstall then
    Exit;
  Desktop := ExpandConstant('{autodesktop}\');
  if WizardIsTaskSelected('desktopicon') and FileExists(Desktop + '秒启工具箱.lnk') then
    SHChangeNotify(SHCNE_UPDATEITEM, SHCNF_PATHW, Desktop + '秒启工具箱.lnk', 0);
  if RetirePreviousShortcuts then
  begin
    OldExe := PreviousDir + '\JchTools.exe';
    NewExe := ActiveDir + '\JchTools.exe';
    OldGroup := ExpandConstant('{userprograms}\JchTools\');
    NewGroup := ExpandConstant('{group}\');
    QuickLaunch := ExpandConstant('{userappdata}\Microsoft\Internet Explorer\Quick Launch\');
    RetireShortcut(OldGroup + 'JchTools.lnk', NewGroup + '秒启工具箱.lnk', OldExe, NewExe, True);
    RetireShortcut(OldGroup + '卸载 JchTools.lnk', NewGroup + '卸载秒启工具箱.lnk',
      ExpandConstant('{uninstallexe}'), ExpandConstant('{uninstallexe}'), True);
    RetireShortcut(Desktop + 'JchTools.lnk', Desktop + '秒启工具箱.lnk', OldExe, NewExe,
      WizardIsTaskSelected('desktopicon'));
    RetireShortcut(QuickLaunch + 'JchTools.lnk', QuickLaunch + '秒启工具箱.lnk', OldExe, NewExe,
      WizardIsTaskSelected('quicklaunchicon'));
    // 仅删除空目录；其中还有其他程序或用户自建入口时保留。
    RemoveDir(RemoveBackslashUnlessRoot(OldGroup));
  end;
  CompletePostInstall;
end;
#else
procedure CurStepChanged(CurStep: TSetupStep);
begin
  ObserveUpdateStep(CurStep);
  if CurStep = ssPostInstall then
    CompletePostInstall;
end;
#endif

procedure RemoveOwnedStartupAndActivation;
var
  ExePath: String;
begin
  if ValueMatches('{#SnapRunKey}', 'JchToolsSnapOcr', SnapCommand(ActiveDir)) and
    RegDeleteValue(HKCU, '{#SnapRunKey}', 'JchToolsSnapOcr') then
    RegDeleteValue(HKCU, '{#SnapApprovalKey}', 'JchToolsSnapOcr');
  if ValueMatches('{#UpdateProtocolKey}\shell\open\command', '', UpdateCommand(ActiveDir)) and
    RegDeleteValue(HKCU, '{#UpdateProtocolKey}\shell\open\command', '') then
  begin
    RegDeleteKeyIfEmpty(HKCU, '{#UpdateProtocolKey}\shell\open\command');
    RegDeleteKeyIfEmpty(HKCU, '{#UpdateProtocolKey}\shell\open');
    RegDeleteKeyIfEmpty(HKCU, '{#UpdateProtocolKey}\shell');
    if ValueMatches('{#UpdateProtocolKey}', '', 'URL:秒启工具箱更新') then
      RegDeleteValue(HKCU, '{#UpdateProtocolKey}', '');
    if ValueMatches('{#UpdateProtocolKey}', 'URL Protocol', '') then
      RegDeleteValue(HKCU, '{#UpdateProtocolKey}', 'URL Protocol');
    RegDeleteKeyIfEmpty(HKCU, '{#UpdateProtocolKey}');
  end;
  ExePath := ActiveDir + '\JchTools.exe';
  if ValueMatches('{#UpdateAppIdKey}', 'IconUri', ExePath) and
    RegDeleteValue(HKCU, '{#UpdateAppIdKey}', 'IconUri') then
  begin
    if ValueMatches('{#UpdateAppIdKey}', 'DisplayName', '秒启工具箱') then
      RegDeleteValue(HKCU, '{#UpdateAppIdKey}', 'DisplayName');
    RegDeleteKeyIfEmpty(HKCU, '{#UpdateAppIdKey}');
  end;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  RegisteredDirectory, InstallRoot, Parameters, Failure: String;
  ResultCode: Integer;
begin
  if CurUninstallStep = usPostUninstall then
  begin
    Log('清理本安装的启动项和更新通知：' + ActiveDir);
    RemoveOwnedStartupAndActivation;
    if RegQueryStringValue(HKCU, '{#InstallLocationKey}', 'InstallDir', RegisteredDirectory) and
      (CompareText(RemoveBackslashUnlessRoot(RegisteredDirectory),
        RemoveBackslashUnlessRoot(ActiveDir)) = 0) then
    begin
      RegDeleteValue(HKCU, '{#InstallLocationKey}', 'InstallDir');
      RegDeleteKeyIfEmpty(HKCU, '{#InstallLocationKey}');
    end;
    Exit;
  end;
  // 确认卸载后、实际删除前才停止后台；取消确认不影响凭据维护。
  if CurUninstallStep <> usUninstall then
    Exit;
  ActiveDir := PreviousProgramDir;
  InstallRoot := RemoveBackslashUnlessRoot(ExpandConstant('{app}'));
  Parameters := '-NoLogo -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "' +
    ActiveDir + '\close-installed-processes.ps1' + '" -Uninstall -InstallDirectory "' +
    InstallRoot + '" -ControllerPath "' + ActiveDir + '\JchTools.exe"';
  try
    if not ExecAndLogOutput(MaintenancePowerShell, Parameters, ExpandConstant('{app}'),
      SW_SHOWNORMAL, ewWaitUntilTerminated, ResultCode, nil) then
      Failure := '无法启动 Windows PowerShell：' + SysErrorMessage(ResultCode)
    else if ResultCode <> 0 then
      Failure := Format('关闭本安装后台失败（退出码 %d）。', [ResultCode])
    else
    begin
      // CIM 可能看不到高权限进程。不能把占用的安装镜像留到重启再删除。
      Failure := CheckUninstallImage(ActiveDir + '\JchTools.exe');
      if Failure = '' then
        Failure := CheckUninstallImage(ActiveDir + '\snap-ocr-worker.exe');
      if (Failure = '') and (CompareText(ActiveDir, InstallRoot) <> 0) then
      begin
        Failure := CheckUninstallImage(InstallRoot + '\JchTools.exe');
        if Failure = '' then
          Failure := CheckUninstallImage(InstallRoot + '\snap-ocr-worker.exe');
      end;
    end;
  except
    Failure := GetExceptionMessage;
  end;
  if Failure <> '' then
  begin
    Log(Failure);
    SuppressibleMsgBox('无法关闭秒启工具箱或相关后台，已停止卸载。请关闭程序后重试。' + #13#10 +
      Failure, mbError, MB_OK, IDOK);
    Abort;
  end;
end;
