const
  LegacyHost = 'snap-ocr-worker.exe';
  BackgroundHost = 'JchTools.Background.exe';
  DesktopExe = 'JchTools.exe';
  ApRunValue = 'JchToolsSnapOcr';
  CliOwnerValue = 'CliSha256';
  TxDirName = '.jchtools-install-rollback';
var
  InstallRoot, ActiveDir, PreviousRoot, PreviousDir, StageDir, Cli, OldUninstaller, Attempt: String;
  ExistingInstall, IsolatedInstall: Boolean;
  LauncherPid, InstallerPid, KeeperHandle: LongInt;
  HandoffDir, InspectionFailure: String;
  LeaseStarted, LeaseAccepted, CanLaunch, BundledControllerExtracted: Boolean;

function GetInstallerPid: LongInt;
  external 'GetCurrentProcessId@kernel32.dll stdcall';
function PayloadAttributes(Name: String): Cardinal;
  external 'GetFileAttributesW@kernel32.dll stdcall';
function OpenForReplacement(Name: String; Access, Share: Cardinal; Security: Integer;
  Disposition, Attributes: Cardinal; Template: Integer): Integer;
  external 'CreateFileW@kernel32.dll stdcall';
function WriteProbeByte(Handle: Integer; var ByteValue: Byte; Count: Cardinal;
  var Written: Cardinal; Overlapped: Integer): Boolean;
  external 'WriteFile@kernel32.dll stdcall';
function ReleaseFileHandle(Handle: Integer): Boolean;
  external 'CloseHandle@kernel32.dll stdcall';
function ReplaceFileMarker(const Source, Destination: String; Flags: Cardinal): Boolean;
  external 'MoveFileExW@kernel32.dll stdcall';
function OpenKeeper(Access: Cardinal; Inherit, Id: LongInt): LongInt;
  external 'OpenProcess@kernel32.dll stdcall';
function CheckKeeper(Handle: LongInt; TimeoutMs: Cardinal): Cardinal;
  external 'WaitForSingleObject@kernel32.dll stdcall';

procedure RequireLiveLease;
begin
  if not LeaseAccepted or (KeeperHandle = 0) or (CheckKeeper(KeeperHandle, 0) <> 258) then
    RaiseException('维护控制器未确认仍持有租约，停止更改。');
end;
function OpenRegistryKey(Root: Cardinal; Name: String; Options, Access: Cardinal;
  var Key: Cardinal): Integer;
  external 'RegOpenKeyExW@advapi32.dll stdcall';
function QueryRegistryValue(Key: Cardinal; Name: String; Reserved, ValueType,
  Data, DataSize: Cardinal): Integer;
  external 'RegQueryValueExW@advapi32.dll stdcall';
function CloseRegistryKey(Key: Cardinal): Integer;
  external 'RegCloseKey@advapi32.dll stdcall';

function ProgramDir(Param: String): String;
begin
  Result := ActiveDir;
  if Result = '' then Result := ExpandConstant('{app}');
end;

function StagingDir(Param: String): String;
begin
  Result := StageDir;
end;

function ReadStringValue(const Key, Name: String; var Exists: Boolean; var Value: String): Boolean;
var
  Handle: Cardinal;
  Status: Integer;
begin
  Status := OpenRegistryKey($80000001, Key, 0, 1, Handle);
  if Status = 0 then
  begin
    Status := QueryRegistryValue(Handle, Name, 0, 0, 0, 0);
    CloseRegistryKey(Handle);
  end;
  Exists := Status = 0;
  Value := '';
  Result := (Status = 2) or (Status = 3) or (Exists and RegQueryStringValue(HKCU, Key, Name, Value));
  if not Result then Log(Format('注册登记不可读取：%s / %s（Windows %d）', [Key, Name, Status]));
end;

function ExistingValue(const Key, Name: String): String;
var
  Exists: Boolean;
begin
  if not ReadStringValue(Key, Name, Exists, Result) then
    RaiseException('无法核实当前登记：' + Key + ' / ' + Name);
end;

function RegistryKeyMissing(const Name: String): Boolean;
var
  Key: Cardinal;
  Status: Integer;
begin
  Status := OpenRegistryKey($80000001, Name, 0, 1, Key);
  if Status = 0 then CloseRegistryKey(Key);
  if (Status <> 0) and (Status <> 2) and (Status <> 3) then
    RaiseException('无法核实当前登记：' + Name + '。' + SysErrorMessage(Status));
  Result := (Status = 2) or (Status = 3);
end;

function ValueMatches(const Key, Name, Expected: String): Boolean;
var
  Actual: String;
begin
  Result := RegQueryStringValue(HKCU, Key, Name, Actual) and (Actual = Expected);
end;

function RequirePath(const Path: String): String;
var
  Normal: String;
begin
  Normal := Path;
  if Copy(Normal, 1, 4) = '\\?\' then Delete(Normal, 1, 4);
  if (Length(Normal) < 3) or (Copy(Normal, 2, 2) <> ':\') or (Pos('"', Normal) > 0) or
    (Pos(#10, Normal) > 0) or (Pos(#13, Normal) > 0) then
    RaiseException('安装位置不是有效的本地绝对路径。');
  Result := RemoveBackslashUnlessRoot(ExpandFileName(Normal));
end;

function SameInstallPath(const A, B: String): Boolean;
begin
  Result := SameText(RemoveBackslashUnlessRoot(A), RemoveBackslashUnlessRoot(B));
end;

procedure CheckPathAncestors(const Path: String);
var
  Parent, Dir: String;
  Attributes: Cardinal;
begin
  Dir := Path;
  while Dir <> '' do
  begin
    Attributes := PayloadAttributes(Dir);
    if (Attributes <> $FFFFFFFF) and ((Attributes and $410) <> $10) then
      RaiseException('路径不是可确认归属的普通目录：' + Dir);
    Parent := ExtractFileDir(Dir);
    if SameInstallPath(Dir, Parent) then Exit;
    Dir := Parent;
  end;
end;

function NumberedDirUnder(const Dir, Root: String): Boolean;
var
  Name, Prefix: String;
  I: Integer;
begin
  Result := False;
  if not SameInstallPath(ExtractFileDir(Dir), Root) then Exit;
  Name := ExtractFileName(Dir);
  Prefix := 'JchTools-update-';
  if Copy(Name, 1, Length(Prefix)) <> Prefix then
  begin
    Prefix := '秒启工具箱-update-';
    if Copy(Name, 1, Length(Prefix)) <> Prefix then Exit;
  end;
  // 按解码后的字符位置检查，不把单个 Char 作为 Pos 的字符串参数。
  if Length(Name) <= Length(Prefix) then Exit;
  for I := Length(Prefix) + 1 to Length(Name) do
    if (Name[I] < '0') or (Name[I] > '9') then Exit;
  Result := True;
end;

function NumberedDir(const Dir: String): Boolean;
begin
  Result := NumberedDirUnder(Dir, InstallRoot);
end;

function UnquotedExecutable(const Command: String): String;
var
  Quoted: String;
  EndQuote: Integer;
begin
  Result := '';
  if Copy(Command, 1, 1) = '"' then
  begin
    Quoted := Copy(Command, 2, Length(Command));
    EndQuote := Pos('"', Quoted);
    if EndQuote > 0 then Result := Copy(Quoted, 1, EndQuote - 1);
  end
  else if CompareText(ExtractFileExt(Command), '.exe') = 0 then Result := Command;
end;

function LegacyProgramPair(const Directory: String): Boolean;
var Prefix: String;
begin
  Prefix := AddBackslash(Directory);
  Result := ((PayloadAttributes(Prefix + DesktopExe) and $410) = 0) and
    (((PayloadAttributes(Prefix + LegacyHost) and $410) = 0) or
     ((PayloadAttributes(Prefix + BackgroundHost) and $410) = 0));
end;

procedure ResolveInstall(const Target: String; Uninstalling: Boolean);
var
  RootRecord, ActiveRecord, UninstallerName, UninstallerId: String;
  I: Integer;
begin
  InstallRoot := RequirePath(Target);
  if SameInstallPath(InstallRoot, ExtractFileDrive(InstallRoot) + '\') then
    RaiseException('拒绝在磁盘或共享根目录安装或卸载。');
  CheckPathAncestors(InstallRoot);
  ExistingInstall := not RegistryKeyMissing('{#UninstallKey}');
  RootRecord := ExistingValue('{#UninstallKey}', 'InstallLocation');
  ActiveRecord := ExistingValue('{#InstallLocationKey}', 'InstallDir');
  OldUninstaller := '';
  if RootRecord <> '' then
  begin
    if not SameInstallPath(RequirePath(RootRecord), InstallRoot) then
      RaiseException('请选择上一次登记的安装目录，不能更换目录绕过维护：' + RootRecord);
    OldUninstaller := UnquotedExecutable(ExistingValue('{#UninstallKey}', 'UninstallString'));
    if OldUninstaller <> '' then
    begin
      OldUninstaller := RequirePath(OldUninstaller);
      UninstallerName := Lowercase(ExtractFileName(OldUninstaller));
      UninstallerId := Copy(UninstallerName, 6, Length(UninstallerName) - 9);
      if not SameInstallPath(ExtractFileDir(OldUninstaller), InstallRoot) or
        (Copy(UninstallerName, 1, 5) <> 'unins') or (ExtractFileExt(UninstallerName) <> '.exe') or
        (UninstallerId = '') then RaiseException('无法核实原卸载程序归属。');
      for I := 1 to Length(UninstallerId) do
        if Pos(UninstallerId[I], '0123456789') = 0 then RaiseException('原卸载程序位置不符合登记。');
    end;
  end;
  if not Uninstalling and (ActiveRecord = '') and LegacyProgramPair(InstallRoot) then
  begin
    ExistingInstall := True;
    ActiveRecord := InstallRoot;
  end;
  if ExistingInstall and (RootRecord = '') and (ActiveRecord = '') then
    RaiseException('原安装位置登记不完整，无法确认维护归属。');
  ActiveDir := InstallRoot;
  if ActiveRecord <> '' then
  begin
    ActiveDir := RequirePath(ActiveRecord);
    if not SameInstallPath(ActiveDir, InstallRoot) and not NumberedDir(ActiveDir) then
      RaiseException('实际程序目录属于其他安装或无法核实：' + ActiveRecord);
    ExistingInstall := True;
  end;
  CheckPathAncestors(ActiveDir);
  if Uninstalling and (not ExistingInstall) and FileExists(InstallRoot + '\' + DesktopExe) then
    RaiseException('目标中已有未登记的副本，未接管其文件和入口。');
  if Uninstalling and not ExistingInstall then
    RaiseException('未找到本安装原有登记，无法继续维护。');
#ifdef ReviewRemediationRoot
  Cli := ExpandConstant('{#ReviewRemediationRoot}\WindowsApps\jchocr.exe');
#else
  Cli := ExpandConstant('{localappdata}\Microsoft\WindowsApps\jchocr.exe');
#endif
  if Uninstalling then CheckPathAncestors(ExtractFileDir(Cli));
  Log(Format('维护定位：尝试=%s 安装根=%s 程序目录=%s 命令=%s 原版本=%s', [Attempt,
    InstallRoot, ActiveDir, Cli, ExistingValue('{#UninstallKey}', 'DisplayVersion')]));
end;

procedure VerifyUpgradeSource(const Target: String);
var
  RecordedRoot, RecordedDir, SourceRoot, SourceDir, DeploymentRoot: String;
begin
  PreviousRoot := '';
  PreviousDir := '';
  OldUninstaller := '';
  ExistingInstall := True;
  RecordedRoot := ExistingValue('{#UninstallKey}', 'InstallLocation');
  RecordedDir := ExistingValue('{#InstallLocationKey}', 'InstallDir');
  ExistingInstall := not RegistryKeyMissing('{#UninstallKey}') or (RecordedDir <> '');
  if RecordedRoot <> '' then SourceRoot := RequirePath(RecordedRoot)
  else SourceRoot := RequirePath(Target);
  if SameInstallPath(SourceRoot, ExtractFileDrive(SourceRoot) + '\') then
    RaiseException('旧版登记指向磁盘根目录，未确认归属。');
  if RecordedDir <> '' then SourceDir := RequirePath(RecordedDir)
  else SourceDir := SourceRoot;
  if not SameInstallPath(SourceDir, SourceRoot) and
    ((RecordedRoot = '') or not NumberedDirUnder(SourceDir, SourceRoot)) then
  begin
    // Inno 可能已经写入本轮卸载根，但实际目录仍是上一次成功发布的版本。
    // 只沿用独立的活动目录登记，并核实旧程序映像对；不从目标目录寻找另一副本。
    if (RecordedDir = '') or not LegacyProgramPair(SourceDir) then
      RaiseException('实际程序目录不属于已登记的旧根：' + SourceDir);
    SourceRoot := ExtractFileDir(SourceDir);
    if not NumberedDirUnder(SourceDir, SourceRoot) or not FileExists(SourceDir + '\update-installed') then
      SourceRoot := SourceDir;
  end;
  CheckPathAncestors(SourceDir);
  // 有效的原卸载根也证明旧目录；缺少实际目录登记时不能因旧主程序缺失而跳过后台核对。
  if ((RecordedRoot = '') or RegistryKeyMissing('{#UninstallKey}')) and not LegacyProgramPair(SourceDir) then Exit;

  PreviousRoot := SourceRoot;
  PreviousDir := SourceDir;
  ExistingInstall := True;
  Log(Format('核实旧程序归属：尝试=%s 旧根=%s 程序=%s 新根=%s', [Attempt,
    PreviousRoot, PreviousDir, InstallRoot]));

  // 原卸载程序单独核实；过期或损坏的卸载命令不妨碍迁移已核实的程序入口。
  if RecordedRoot = '' then Exit;
  DeploymentRoot := InstallRoot;
  try
    try
      ResolveInstall(PreviousRoot, False);
      if not SameInstallPath(ActiveDir, PreviousDir) then OldUninstaller := '';
    except
      OldUninstaller := '';
      Log('保留旧卸载程序：' + GetExceptionMessage);
    end;
  finally
    InstallRoot := DeploymentRoot;
    ExistingInstall := True;
  end;
end;

procedure ResolveUpgradeSource(const Target: String);
begin
  try
    VerifyUpgradeSource(Target);
  except
    Log('保留未核实归属的旧版：' + GetExceptionMessage);
  end;
  IsolatedInstall := ExistingInstall and (PreviousDir = '');
  ActiveDir := PreviousDir;
  if ActiveDir = '' then ActiveDir := InstallRoot;
end;

procedure CheckWritableFile(const Path: String);
var
  Attributes: Cardinal;
  Handle, ErrorCode, Retry: Integer;
begin
  CheckPathAncestors(ExtractFileDir(Path));
  Attributes := PayloadAttributes(Path);
  if (Attributes <> $FFFFFFFF) and ((Attributes and $411) <> 0) then
    RaiseException('目标是只读文件、目录或链接，未替换：' + Path);
  // 仅等待短暂共享冲突和文件锁；不创建、截断或标记删除。
  for Retry := 0 to 20 do
  begin
    Handle := OpenForReplacement(Path, $00010002, 7, 0, 3, 0, 0);
    if Handle <> -1 then
    begin
      ReleaseFileHandle(Handle);
      Exit;
    end;
    ErrorCode := DLLGetLastError;
    if (ErrorCode = 2) or (ErrorCode = 3) then Exit;
    if ((ErrorCode <> 32) and (ErrorCode <> 33)) or (Retry = 20) then
    begin
      Log(Format('无法替换 %s（Windows %d：%s）', [Path, ErrorCode, SysErrorMessage(ErrorCode)]));
      RaiseException('文件仍被占用或无法写入：' + Path + '。' + SysErrorMessage(ErrorCode));
    end;
    Sleep(100);
  end;
end;

function ReadMarker(const Path: String): String;
var
  Raw: AnsiString;
  Size: Int64;
begin
  Result := '';
  if ((PayloadAttributes(Path) and $410) = 0) and FileSize64(Path, Size) and
    (Size > 0) and (Size <= 4096) and LoadStringFromFile(Path, Raw) then
    Result := Trim(Utf8Decode(Raw));
end;

// 待处理命令记录是纯 ASCII；不能把带额外空白的未知文件当成同一条记录。
function ExactCliRecord(const Path, Expected: String): Boolean;
var
  Size: Int64;
begin
  Result := (Expected <> '') and FileSize64(Path, Size) and (Size = Length(Expected)) and
    (ReadMarker(Path) = Expected);
end;

function StoreMarker(const Path, Value, Expected: String): Boolean;
var
  Temp: String;
  Flags: Cardinal;
begin
  Result := False;
  Flags := 8; // MOVEFILE_WRITE_THROUGH；默认不覆盖。
  if FileOrDirExists(Path) then
  begin
    if (PayloadAttributes(Path) and $410) <> 0 then Exit;
    if ReadMarker(Path) = Value then
    begin
      Result := True;
      Exit;
    end;
    if not ExactCliRecord(Path, Expected) then Exit;
    Flags := Flags or 1; // MOVEFILE_REPLACE_EXISTING，只允许替换已核实的旧记录。
  end;
  Temp := GenerateUniqueName(ExtractFileDir(Path), '.tmp');
  if SaveStringToFile(Temp, Utf8Encode(Value), False) then
    Result := ReplaceFileMarker(Temp, Path, Flags);
  if not Result then DeleteFile(Temp);
end;

function WriteMarker(const Path, Value: String): Boolean;
begin
  Result := StoreMarker(Path, Value, '');
end;

function BundledController: String;
begin
  if not BundledControllerExtracted then
  begin
    ExtractTemporaryFile('JchTools-maintenance.exe');
    BundledControllerExtracted := True;
  end;
  Result := ExpandConstant('{tmp}\JchTools-maintenance.exe');
end;

function BeginLease(Uninstalling: Boolean; CliOwned: Boolean): String;
var
  Source, Controller, CliArgument, MaintenanceRoot, Parameters, PidText, Rejection: String;
  I, Code, KeeperPid: Integer;
begin
  Result := '';
  if LeaseAccepted then
  begin
    RequireLiveLease;
    Exit;
  end;
  if LeaseStarted then
  begin
    Result := '上一次维护结果尚未确认，请关闭当前向导再重新发起。';
    Exit;
  end;
  try
    // 应用内更新的诊断编号可能包含十六进制字母；本地维护凭据始终以实际安装 PID 开头。
    if LauncherPid = 0 then
      HandoffDir := ExpandConstant('{tmp}\maintenance-') + IntToStr(InstallerPid) + '-' +
        IntToStr(Random(1000000000));
    CheckPathAncestors(HandoffDir);
    if not ForceDirectories(HandoffDir) then RaiseException('无法建立维护交接目录。');
    Controller := HandoffDir + '\JchTools-maintenance.exe';
    // 新版手动交接由与本机登记原映像完全相同的临时副本发出，不把原文件占用到替换之后。
    if Uninstalling then
      Source := ActiveDir + '\' + DesktopExe
    else
      Source := BundledController;
    if not Uninstalling and (LauncherPid <> 0) then
      Controller := Source
    else
    begin
      CheckWritableFile(Controller);
      if not CopyFile(Source, Controller, True) then RaiseException('无法准备维护控制器。');
    end;
    CliArgument := '-';
#ifndef ReviewRemediationRoot
    if CliOwned then CliArgument := Cli;
#endif
    PidText := IntToStr(InstallerPid);
    MaintenanceRoot := InstallRoot;
    if not Uninstalling then MaintenanceRoot := PreviousRoot;
    Parameters := '--maintenance-stop ' + AddQuotes(MaintenanceRoot) + ' ' + AddQuotes(ActiveDir) +
      ' ' + AddQuotes(CliArgument) + ' ' + PidText + ' ' + AddQuotes(HandoffDir);
    if LauncherPid <> 0 then Parameters := Parameters + ' ' + IntToStr(LauncherPid);
    if not Uninstalling then Parameters := Parameters + ' install';
    Log(Format('启动维护交接：尝试=%s 安装进程=%d 发起进程=%d 控制器=%s', [Attempt,
      InstallerPid, LauncherPid, Source]));
    if not Exec(Controller, Parameters, HandoffDir, SW_HIDE, ewNoWait, Code) then
      RaiseException('无法启动维护控制器：' + SysErrorMessage(Code));
    LeaseStarted := True;
    for I := 0 to 450 do
    begin
      if not Uninstalling and (I = 100) then Break;
      Rejection := ReadMarker(HandoffDir + '\rejected');
      if Rejection <> '' then RaiseException(Rejection);
      if ReadMarker(HandoffDir + '\accepted') = PidText then
      begin
        KeeperPid := StrToIntDef(ReadMarker(HandoffDir + '\keeper'), 0);
        if KeeperPid <= 0 then RaiseException('交接回执缺少维护控制器身份。');
        KeeperHandle := OpenKeeper($00100000, 0, KeeperPid);
        LeaseAccepted := True;
        RequireLiveLease;
        Log(Format('本轮维护交接已核实并接受：尝试=%s 维护进程=%d', [Attempt, KeeperPid]));
        Exit;
      end;
      if I < 450 then Sleep(100);
    end;
    RaiseException('空闲交接未按期确认；请等待现有任务结束并从托盘正常退出，再重新发起。');
  except
    Result := GetExceptionMessage;
  end;
end;

procedure ReleaseLease;
var
  PidText: String;
  I: Integer;
begin
  if KeeperHandle <> 0 then
  begin
    ReleaseFileHandle(KeeperHandle);
    KeeperHandle := 0;
  end;
  if not LeaseStarted then Exit;
  LeaseStarted := False;
  PidText := IntToStr(InstallerPid);
  if not WriteMarker(HandoffDir + '\release', PidText) then
  begin
    Log('无法请求结束本轮维护租约；控制器只能在安装进程退出后放行。');
    Exit;
  end;
  if not LeaseAccepted then Exit;
  LeaseAccepted := False;
  for I := 0 to 30 do
  begin
    if ReadMarker(HandoffDir + '\released') = PidText then
    begin
      CanLaunch := True;
      Log('已确认本轮租约释放：' + Attempt);
      Exit;
    end;
    if I < 30 then Sleep(100);
  end;
  Log('未确认维护租约释放；不自动运行，关闭向导后可手动打开。');
end;

procedure InspectionOutput(const Line: String; const Error, FirstLine: Boolean);
begin
  if not Error and (Pos('JCHUPDATE_ERROR:', Line) = 1) then
    InspectionFailure := Copy(Line, Length('JCHUPDATE_ERROR:') + 1, Length(Line));
  Log(Line);
end;

procedure VerifyUninstallProcesses(CliOwned: Boolean);
var
  Shell, Script, Params, CliArgument: String;
  ExitCode: Integer;
begin
  Script := ActiveDir + '\close-installed-processes.ps1';
  if not SameText(GetSHA256OfFile(Script), '{#GetSHA256OfFile("close-installed-processes.ps1")}') then
    RaiseException('维护检查脚本已变更，无法确认进程归属，请先修复安装。');
  CliArgument := '-';
  if CliOwned then CliArgument := Cli;
  Params := '-NoLogo -NoProfile -NonInteractive -ExecutionPolicy Bypass -File ' + AddQuotes(Script) +
    ' -InstallDirectory ' + AddQuotes(InstallRoot) + ' -ProgramDirectory ' + AddQuotes(ActiveDir) +
    ' -CliPath ' + AddQuotes(CliArgument);
  Shell := ExpandConstant('{sysnative}\WindowsPowerShell\v1.0\powershell.exe');
  if not FileExists(Shell) then Shell := ExpandConstant('{sys}\WindowsPowerShell\v1.0\powershell.exe');
  InspectionFailure := '';
  if not ExecAndLogOutput(Shell, Params, ExpandConstant('{tmp}'), SW_HIDE,
    ewWaitUntilTerminated, ExitCode, @InspectionOutput) then
    RaiseException('无法核实进程是否已释放：' + SysErrorMessage(ExitCode));
  if ExitCode <> 0 then
  begin
    if InspectionFailure = '' then InspectionFailure := Format('进程检查未通过（退出码 %d）。', [ExitCode]);
    RaiseException(InspectionFailure);
  end;
  RequireLiveLease;
  Log('进程复核通过：' + Attempt);
end;
