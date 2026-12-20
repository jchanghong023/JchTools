const
  LegacyHost = 'snap-ocr-worker.exe';
  BackgroundHost = 'JchTools.Background.exe';
  DesktopExe = 'JchTools.exe';
  ApRunValue = 'JchToolsSnapOcr';
  CliOwnerValue = 'CliSha256';
  TxDirName = '.jchtools-install-rollback';
var
  InstallRoot, ActiveDir, Cli, OldUninstaller, Attempt: String;
  ExistingInstall, AppUpdate, ReuseCli: Boolean;
  LauncherPid, InstallerPid, KeeperHandle: LongInt;
  HandoffDir, ReceiptId, ReceiptResult, InspectionFailure: String;
  LeaseStarted, LeaseAccepted, CanLaunch, BundledControllerExtracted: Boolean;

function GetInstallerPid: LongInt;
  external 'GetCurrentProcessId@kernel32.dll stdcall';
function PayloadAttributes(Name: String): Cardinal;
  external 'GetFileAttributesW@kernel32.dll stdcall';
function OpenForReplacement(Name: String; Access, Share: Cardinal; Security: Integer;
  Disposition, Attributes: Cardinal; Template: Integer): Integer;
  external 'CreateFileW@kernel32.dll stdcall';
function ReleaseFileHandle(Handle: Integer): Boolean;
  external 'CloseHandle@kernel32.dll stdcall';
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
  Result := (Status = 2) or (Exists and RegQueryStringValue(HKCU, Key, Name, Value));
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
  if (Status <> 0) and (Status <> 2) then
    RaiseException('无法核实当前登记：' + Name + '。' + SysErrorMessage(Status));
  Result := Status = 2;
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

function NumberedDir(const Dir: String): Boolean;
var
  Name: String;
  I: Integer;
begin
  Result := False;
  if not SameInstallPath(ExtractFileDir(Dir), InstallRoot) then Exit;
  Name := ExtractFileName(Dir);
  if Pos('JchTools-update-', Name) = 1 then Delete(Name, 1, Length('JchTools-update-'))
  else if Pos('秒启工具箱-update-', Name) = 1 then Delete(Name, 1, Length('秒启工具箱-update-'))
  else Exit;
  if Name = '' then Exit;
  for I := 1 to Length(Name) do
    if Pos(Name[I], '0123456789') = 0 then Exit;
  Result := True;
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
  if (not ExistingInstall) and FileExists(InstallRoot + '\' + DesktopExe) then
    RaiseException('目标中已有未登记的副本，未接管其文件和入口。');
  if (AppUpdate or Uninstalling) and not ExistingInstall then
    RaiseException('未找到本安装原有登记，无法继续维护。');
#ifdef ReviewRemediationRoot
  Cli := ExpandConstant('{#ReviewRemediationRoot}\WindowsApps\jchocr.exe');
#else
  Cli := ExpandConstant('{localappdata}\Microsoft\WindowsApps\jchocr.exe');
#endif
  CheckPathAncestors(ExtractFileDir(Cli));
  Log(Format('维护定位：尝试=%s 安装根=%s 程序目录=%s 命令=%s 原版本=%s', [Attempt,
    InstallRoot, ActiveDir, Cli, ExistingValue('{#UninstallKey}', 'DisplayVersion')]));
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
      RaiseException('文件仍被占用或无法写入，原程序已保留。请稍后重试。');
    end;
    Sleep(100);
  end;
end;

function InstallCli: Boolean;
begin
  Result := not ReuseCli;
end;

function LeaseReleased: Boolean;
begin
  Result := CanLaunch;
end;

function WriteMarker(const Path, Value: String): Boolean;
var
  Temp: String;
begin
  Result := False;
  if FileOrDirExists(Path) then Exit;
  Temp := GenerateUniqueName(ExtractFileDir(Path), '.tmp');
  if not SaveStringToFile(Temp, Utf8Encode(Value), False) then Exit;
  Result := RenameFile(Temp, Path);
  if not Result then DeleteFile(Temp);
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

procedure WriteReceipt;
var
  Path: String;
begin
  Log(Format('安装终态：尝试=%s 版本={#Version} 结果=%s', [Attempt, ReceiptResult]));
  if not AppUpdate or (ReceiptId = '') then Exit;
  Path := AddBackslash(ExtractFileDir(ExpandConstant('{srcexe}'))) + 'installer-' + ReceiptId + '.result';
  if not WriteMarker(Path, ReceiptResult) then Log('无法写入本轮安装回执：' + Path);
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
  Source, Controller, CliArgument, Parameters, PidText, Rejection: String;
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
    if LauncherPid = 0 then
      HandoffDir := ExpandConstant('{tmp}\maintenance-' + Attempt);
    CheckPathAncestors(HandoffDir);
    if not ForceDirectories(HandoffDir) then RaiseException('无法建立维护交接目录。');
    Controller := HandoffDir + '\JchTools-maintenance.exe';
    // 新版手动交接由与本机登记原映像完全相同的临时副本发出，不把原文件占用到替换之后。
    if Uninstalling or ((LauncherPid = 0) and FileExists(ActiveDir + '\' + BackgroundHost) and
      not FileExists(InstallRoot + '\' + TxDirName + '\unfinished')) then
      Source := ActiveDir + '\' + DesktopExe
    else
      Source := BundledController;
    if LauncherPid <> 0 then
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
    Parameters := '--maintenance-stop ' + AddQuotes(InstallRoot) + ' ' + AddQuotes(ActiveDir) +
      ' ' + AddQuotes(CliArgument) + ' ' + PidText + ' ' + AddQuotes(HandoffDir);
    if LauncherPid <> 0 then Parameters := Parameters + ' ' + IntToStr(LauncherPid);
    Log(Format('启动空闲交接：尝试=%s 安装进程=%d 发起进程=%d 控制器=%s', [Attempt,
      InstallerPid, LauncherPid, Source]));
    if not Exec(Controller, Parameters, HandoffDir, SW_HIDE, ewNoWait, Code) then
      RaiseException('无法启动维护控制器：' + SysErrorMessage(Code));
    LeaseStarted := True;
    for I := 0 to 450 do
    begin
      Rejection := ReadMarker(HandoffDir + '\rejected');
      if Rejection <> '' then RaiseException(Rejection);
      if ReadMarker(HandoffDir + '\accepted') = PidText then
      begin
        KeeperPid := StrToIntDef(ReadMarker(HandoffDir + '\keeper'), 0);
        if KeeperPid <= 0 then RaiseException('交接回执缺少维护控制器身份。');
        KeeperHandle := OpenKeeper($00100000, 0, KeeperPid);
        LeaseAccepted := True;
        RequireLiveLease;
        Log(Format('本轮空闲交接已核实并接受：尝试=%s 维护进程=%d', [Attempt, KeeperPid]));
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

procedure VerifyReleasedProcesses(Uninstalling, CliOwned: Boolean);
var
  Shell, Script, Params, CliArgument: String;
  ExitCode: Integer;
begin
  Script := ActiveDir + '\close-installed-processes.ps1';
  if not Uninstalling then
  begin
    ExtractTemporaryFile('close-installed-processes.ps1');
    Script := ExpandConstant('{tmp}\close-installed-processes.ps1');
  end
  else if not SameText(GetSHA256OfFile(Script), '{#GetSHA256OfFile("close-installed-processes.ps1")}') then
    RaiseException('维护检查脚本已变更，无法确认进程归属，请先修复安装。');
  CliArgument := '-';
  if CliOwned then CliArgument := Cli;
  Params := '-NoLogo -NoProfile -NonInteractive -ExecutionPolicy Bypass -File ' + AddQuotes(Script) +
    ' -InstallDirectory ' + AddQuotes(InstallRoot) + ' -ProgramDirectory ' + AddQuotes(ActiveDir) +
    ' -CliPath ' + AddQuotes(CliArgument);
  if LauncherPid <> 0 then
  begin
    if FileOrDirExists(HandoffDir + '\parent-declined') then
      RaiseException('更新发起方已拒绝退出；请返回程序重新发起。');
    Params := Params + ' -WaitParentId ' + IntToStr(LauncherPid);
  end;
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
  if (LauncherPid <> 0) and FileOrDirExists(HandoffDir + '\parent-declined') then
    RaiseException('更新发起方未确认安全退出；本次不替换程序。');
  RequireLiveLease;
  Log('进程复核通过：' + Attempt);
end;
