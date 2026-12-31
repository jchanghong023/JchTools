const
  ReceiptPrefix = '/JchUpdateDiagnostic=';
  ParentPrefix = '/JchUpdateParent=';
  LeasePrefix = '/JchUpdateLease=';
  SourcePrefix = '/JchUpdateSource=';
  InstallSourcePrefix = '/JchInstallSource=';
  FactsPrefix = '/JchInstallFacts=';
var
  PublicSource, WorkerDir, OriginalRoot, FailureFact: String;
  Installed, RootReady, OriginalRootProvided, PackageReady: Boolean;

function MakeDirectory(Name: String; Security: Integer): Boolean;
  external 'CreateDirectoryW@kernel32.dll stdcall';

procedure StartAttempt;
begin
  InstallerPid := GetInstallerPid;
  Attempt := IntToStr(InstallerPid) + '-' + GetDateTimeString('yyyymmddhhnnss', '-', ':') +
    '-' + IntToStr(Random(1000000000));
end;

function HexAttempt(const Value: String): Boolean;
var I: Integer;
begin
  Result := False;
  if Length(Value) <> 32 then Exit;
  for I := 1 to Length(Value) do
    if Pos(Value[I], '0123456789abcdef') = 0 then Exit;
  Result := True;
end;

function InitializeSetup: Boolean;
var
  I: Integer;
  Arg, Parent, Receipt, Facts: String;
begin
  StartAttempt;
  Result := False;
  WorkerDir := AddBackslash(ExtractFileDir(ExpandConstant('{srcexe}')));
  for I := 1 to ParamCount do
  begin
    Arg := ParamStr(I);
    if Pos(ReceiptPrefix, Arg) = 1 then Receipt := Copy(Arg, Length(ReceiptPrefix) + 1, Length(Arg))
    else if Pos(ParentPrefix, Arg) = 1 then Parent := Copy(Arg, Length(ParentPrefix) + 1, Length(Arg))
    else if Pos(LeasePrefix, Arg) = 1 then HandoffDir := Copy(Arg, Length(LeasePrefix) + 1, Length(Arg))
    else if Pos(SourcePrefix, Arg) = 1 then PublicSource := Copy(Arg, Length(SourcePrefix) + 1, Length(Arg))
    else if Pos(InstallSourcePrefix, Arg) = 1 then
    begin
      OriginalRootProvided := True;
      OriginalRoot := Copy(Arg, Length(InstallSourcePrefix) + 1, Length(Arg));
    end
    else if Pos(FactsPrefix, Arg) = 1 then Facts := Copy(Arg, Length(FactsPrefix) + 1, Length(Arg))
    else if SameText(Arg, '/FORCECLOSEAPPLICATIONS') or SameText(Arg, '/CLOSEAPPLICATIONS') or
      SameText(Arg, '/RESTARTAPPLICATIONS') or (Pos('/LOADINF=', Uppercase(Arg)) = 1) then Exit;
  end;
  if Facts <> '' then
  begin
    Facts := RequirePath(Facts);
    if not SameInstallPath(ExtractFileDir(Facts), WorkerDir) then Exit;
    CheckPathAncestors(Facts);
    if not DirExists(Facts) then Exit;
    WorkerDir := AddBackslash(Facts);
  end;
  if HexAttempt(Receipt) then
  begin
    Attempt := Receipt;
    if (PublicSource <> '') and DirExists(HandoffDir) and
      SameInstallPath(ExtractFileDir(HandoffDir), ExtractFileDir(PublicSource)) and
      (ExtractFileName(HandoffDir) = 'handoff-' + Receipt) then
      LauncherPid := StrToIntDef(Parent, 0);
  end;
  Result := True;
end;

procedure RecordRootError(const Path: String; Reason: Integer);
begin
  Log(Format('安装位置不可写：位置=%s Windows=%d：%s', [Path, Reason, SysErrorMessage(Reason)]));
  if (Reason = 112) or (Reason = 39) then FailureFact := 'destination_disk_full';
end;

function PrepareDirectory(const Path: String): Boolean;
var
  Attributes: Cardinal;
  Reason: Integer;
  Parent: String;
begin
  Attributes := PayloadAttributes(Path);
  if Attributes <> $FFFFFFFF then
  begin
    Result := (Attributes and $410) = $10;
    Exit;
  end;
  Reason := DLLGetLastError;
  Result := False;
  if (Reason <> 2) and (Reason <> 3) then
  begin
    // 属性查询失败不是写入失败，不能由它推断空间不足。
    Log(Format('无法查询安装位置：位置=%s Windows=%d', [Path, Reason]));
    Exit;
  end;
  Parent := ExtractFileDir(Path);
  if (Parent = '') or SameInstallPath(Path, Parent) then Exit;
  if not PrepareDirectory(Parent) then Exit;
  Result := MakeDirectory(Path, 0);
  if not Result then
  begin
    Reason := DLLGetLastError;
    if Reason = 183 then
      Result := (PayloadAttributes(Path) and $410) = $10
    else RecordRootError(Path, Reason);
  end;
end;

function ProbeRoot(const Target: String): Boolean;
var
  Probe, TestFile: String;
  Reason, Handle: Integer;
  Written: Cardinal;
  FreeBytes, TotalBytes: Int64;
  Value: Byte;
begin
  Result := False;
  FailureFact := 'destination_unavailable';
  try
    InstallRoot := RequirePath(Target);
    if SameInstallPath(InstallRoot, ExtractFileDrive(InstallRoot) + '\') then Exit;
    CheckPathAncestors(InstallRoot);
    if not PrepareDirectory(InstallRoot) then Exit;
    Probe := InstallRoot + '\JchTools-update-' + IntToStr(InstallerPid) + IntToStr(Random(1000000000));
    if not MakeDirectory(Probe, 0) then
    begin
      Reason := DLLGetLastError;
      RecordRootError(Probe, Reason);
      Exit;
    end;
    StageDir := Probe;
    TestFile := Probe + '\.write-test';
    Handle := OpenForReplacement(TestFile, $40000000, 0, 0, 1, $04000100, 0);
    Reason := 0;
    if Handle = -1 then Reason := DLLGetLastError
    else
    begin
      Value := 0;
      if not WriteProbeByte(Handle, Value, 1, Written, 0) then Reason := DLLGetLastError
      else if Written <> 1 then Reason := 29;
      ReleaseFileHandle(Handle);
    end;
    if Reason <> 0 then
    begin
      RecordRootError(Probe, Reason);
      Exit;
    end;
    // 先证实目标可写；未知空间不阻断解包。
    if GetSpaceOnDisk64(Probe, FreeBytes, TotalBytes) and (FreeBytes < ExpectedBytes) then
    begin
      FailureFact := 'destination_disk_full';
      Log(Format('目标空间不足：位置=%s 可用=%d 需要=%d', [Probe, FreeBytes, ExpectedBytes]));
      Exit;
    end;
    FailureFact := '';
    Result := True;
  except
    Log('安装位置未核实：' + GetExceptionMessage);
  end;
end;

procedure InitializeWizard;
var
  Target: String;
begin
  // 只探查外层为本轮指定的目标；不能从替代目标识别旧版。
  Target := WizardDirValue;
  ActiveDir := Target;
  BuildFilePlan;
  RootReady := ProbeRoot(Target);
  if not RootReady then Abort;
  if not WriteMarker(WorkerDir + 'deployment-root', InstallRoot) then Abort;
  if not OriginalRootProvided then OriginalRoot := Target;
  ResolveUpgradeSource(OriginalRoot);
  ReadEntryOrigin(PreviousDir, EntryRoot, EntryDir, EntryUninstaller);
#ifdef ReviewRemediationRoot
  Cli := ExpandConstant('{#ReviewRemediationRoot}\WindowsApps\jchocr.exe');
#else
  Cli := ExpandConstant('{localappdata}\Microsoft\WindowsApps\jchocr.exe');
#endif
  RememberCli;
  RememberIcon;
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  Failure: String;
begin
  Result := '';
  NeedsRestart := False;
  if not RootReady or not SameInstallPath(WizardDirValue, InstallRoot) then Abort;
  SelectedDesktop := WizardIsTaskSelected('desktopicon');
  SelectedQuickLaunch := WizardIsTaskSelected('quicklaunchicon');
  if not ExistingInstall then
  begin
    // 无需替换旧文件的新装及重装不启动进程扫描或旧版维护控制器。
    CanLaunch := True;
    Exit;
  end;
  if PreviousDir = '' then Exit;
  Failure := BeginLease(False, False);
  if (Failure <> '') and (LauncherPid <> 0) then
  begin
    Log('原更新交接已结束，改用安装包控制器：' + Failure);
    ReleaseLease;
    LauncherPid := 0;
    Failure := BeginLease(False, False);
  end;
  if (Failure <> '') or FileOrDirExists(HandoffDir + '\isolated') then
  begin
    Log('无法核实旧文件已释放，整套切换：' + Failure);
    IsolatedInstall := True;
  end;
  KeepCliOwnershipBeforeDeploy;
end;

procedure PreservePriorJournal;
var
  Journal, Suffix, Saved: String;
  Decision: Integer;
begin
  Journal := InstallRoot + '\' + TxDirName;
  if not FileOrDirExists(Journal + '\unfinished') then Exit;
  try
    CheckPathAncestors(Journal);
    Suffix := ReadMarker(Journal + '\staging');
    if (Suffix = '') or (Pos('"', Suffix) <> 0) or (Pos(#10, Suffix) <> 0) or (Pos(#13, Suffix) <> 0) then Exit;
    if not Exec(BundledController, '--installer-transaction ' + AddQuotes(Journal) + ' ' + AddQuotes(Suffix),
      ExpandConstant('{tmp}'), SW_HIDE, ewWaitUntilTerminated, Decision) then Exit;
    Log(Format('旧回退材料判定：尝试=%s 结果=%d', [Attempt, Decision]));
    if (Decision <> 10) and (Decision <> 11) then Exit;
    // 完整新版已经核验；把旧回退材料移开创用原位置，绝不把旧清单套在新版文件上。
    Saved := Journal + '-' + Attempt;
    if RenameFile(Journal, Saved) then Log('旧回退材料保存在：' + Saved)
    else Log('旧回退材料无法移开，保留在：' + Journal);
  except
    Log('保留旧回退材料：' + GetExceptionMessage);
  end;
end;

procedure ActivatePackage;
var
  Reply, Candidate, Destination, Params, Mode: String;
  SameRoot: Boolean;
  Code: Integer;
begin
  ActiveDir := StageDir;
  BuildFilePlan;
  VerifyPackage;
  SameRoot := (PreviousRoot <> '') and SameInstallPath(PreviousRoot, InstallRoot);
  if ExistingInstall and not IsolatedInstall then
    try
      RequireLiveLease;
    except
      IsolatedInstall := True;
      Log('维护控制器已退出，保留旧程序：' + GetExceptionMessage);
    end;
  Destination := InstallRoot;
  if IsolatedInstall or (ExistingInstall and not SameRoot) or
    FileOrDirExists(InstallRoot + '\' + TxDirName + '\unfinished') then Mode := 'isolate'
  else if ExistingInstall then
  begin
    Mode := 'replace';
    Destination := PreviousDir;
  end
  else Mode := 'fresh';
  Reply := ExpandConstant('{tmp}\deployed');
  try
    SavePlan(Reply + '.files');
    Params := '--installer-deploy ' + AddQuotes(StageDir) + ' ' + AddQuotes(InstallRoot) + ' ' +
      AddQuotes(Destination) + ' ' + Mode + ' ' + AddQuotes(Reply);
    if Exec(BundledController, Params, ExpandConstant('{tmp}'), SW_HIDE, ewWaitUntilTerminated, Code) then
    begin
      Candidate := ReadMarker(Reply);
      // 临时卷写不下结果时由退出码报告；目标卷事实由控制器写入独占结果文件。
      if Code = 112 then FailureFact := 'temporary_disk_full'
      else if Candidate = 'destination_disk_full' then FailureFact := Candidate
      else if Candidate = 'destination_unavailable' then FailureFact := Candidate;
      if FailureFact <> '' then
      begin
        Log(Format('整包发布未完成：尝试=%s 模式=%s 事实=%s 结果=%d', [Attempt, Mode, FailureFact, Code]));
        Candidate := '';
      end;
      if SameInstallPath(Candidate, StageDir) or
        ((Mode <> 'isolate') and SameInstallPath(Candidate, Destination)) then
        ActiveDir := Candidate;
      Log(Format('整包发布：尝试=%s 模式=%s 实际位置=%s 结果=%d', [Attempt, Mode, ActiveDir, Code]));
    end;
  except
    Log('保留已核验的整套编号目录：' + GetExceptionMessage);
  end;
  if not SameInstallPath(Candidate, StageDir) and
    ((Mode = 'isolate') or not SameInstallPath(Candidate, Destination)) then
    RaiseException('整包发布尚未确认实际落位：' + Candidate);
  // 辅助程序未能回写时绝不能把已被移动或不完整的目录当成成功。
  BuildFilePlan;
  VerifyPackage;
  if (PreviousDir <> '') and not SameInstallPath(PreviousDir, ActiveDir) then
  begin
    if not WriteMarker(ActiveDir + '\.jchtools-previous-runtime', PreviousDir) then
      if not SameRoot or not WriteMarker(InstallRoot + '\.jchtools-previous-runtime', PreviousDir) then
        RaiseException('无法保存前序程序目录，未切换新版入口：' + ActiveDir);
  end;
  if SameRoot then PreservePriorJournal;
  if FileOrDirExists(InstallRoot + '\' + TxDirName + '\unfinished') then
    Log('旧版维护记录仍保留在原处，继续使用已核实的新版目录。');
end;

function PrepareUninstallRegistration: Boolean;
begin
  // Inno 在写入卸载登记前调用此检查。发布失败不得先换掉原卸载登记再重试。
  Result := False;
  try
    if not WriteMarker(WorkerDir + 'activation-started', Attempt) then Abort;
    ActivatePackage;
    PublishRequiredEntries(WorkerDir);
    PackageReady := True;
    Result := True;
  except
    Log('本轮未核实新版落位或入口，未切换卸载登记：' + GetExceptionMessage);
  end;
  if not Result then
  begin
    if FailureFact <> '' then WriteMarker(WorkerDir + 'installed.result', FailureFact);
    Abort;
  end;
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if (CurStep <> ssPostInstall) or not PackageReady then Exit;
  try
    PublishEntries;
    Installed := FileExists(ActiveDir + '\' + DesktopExe) and
      ValueMatches('{#InstallLocationKey}', 'InstallDir', ActiveDir);
#ifndef ReviewRemediationRoot
    Installed := Installed and ShortcutHasTarget(VerifiedMainLink, ActiveDir + '\' + DesktopExe);
#endif
  except
    Installed := False;
    Log('本轮未核实新版入口：' + GetExceptionMessage);
  end;
  ReleaseLease;
  if Installed then
  begin
    RetirePriorIcon;
    if (not IsolatedInstall and CanLaunch) or WriteMarker(WorkerDir + 'no-launch', Attempt) then
      WriteMarker(WorkerDir + 'installed.result', ActiveDir + '\' + DesktopExe);
  end;
end;

procedure DeinitializeSetup;
begin
  ReleaseLease;
  // 只报告本轮的事实；是否改用其他位置由外层决定。
  if not Installed and (FailureFact <> '') then
    WriteMarker(WorkerDir + 'installed.result', FailureFact);
  if (StageDir <> '') and not SameInstallPath(StageDir, ActiveDir) then RemoveDir(StageDir);
  Log(Format('安装终态：尝试=%s 版本={#Version} 实际目录=%s', [Attempt, ActiveDir]));
end;

procedure RemoveOwnedValue(const Key, Name, Data: String);
var
  Present: Boolean;
  Actual: String;
begin
  if not ReadStringValue(Key, Name, Present, Actual) then
    RaiseException('无法确认登记归属：' + Key + ' / ' + Name);
  if not Present then Exit;
  if Actual <> Data then
  begin
    Log('保留指向其他归属的登记：' + Key + ' / ' + Name);
    Exit;
  end;
  if not RegDeleteValue(HKCU, Key, Name) or not ReadStringValue(Key, Name, Present, Actual) or Present then
    RaiseException('未确认移除本安装登记：' + Key + ' / ' + Name);
  Log('已移除本安装登记：' + Key + ' / ' + Name);
end;

function CheckedEntryValue(const Key, Name: String): String;
var Present: Boolean;
begin
  if not ReadStringValue(Key, Name, Present, Result) or (Present and (Result = '')) then
    RaiseException('无法核实入口登记：' + Key + ' / ' + Name);
end;

procedure InspectActivation(var ProtocolTarget, IconTarget: String);
begin
  ProtocolTarget := CheckedEntryValue('{#UpdateProtocolKey}\shell\open\command', '');
  IconTarget := CheckedEntryValue('{#UpdateAppIdKey}', 'IconUri');
end;

procedure RemoveActivation;
var Protocol, ProtocolTarget, IconTarget: String;
begin
  InspectActivation(ProtocolTarget, IconTarget);
  Protocol := '{#UpdateProtocolKey}\shell\open\command';
  if OwnsActivation(ProtocolTarget, ActivationProtocol, ActivationUninstall) then
  begin
    RemoveOwnedValue('{#UpdateProtocolKey}', '', 'URL:秒启工具箱更新');
    RemoveOwnedValue('{#UpdateProtocolKey}', 'URL Protocol', '');
    RemoveOwnedValue(Protocol, '', ProtocolTarget);
    RegDeleteKeyIfEmpty(HKCU, Protocol);
    RegDeleteKeyIfEmpty(HKCU, '{#UpdateProtocolKey}\shell\open');
    RegDeleteKeyIfEmpty(HKCU, '{#UpdateProtocolKey}\shell');
    RegDeleteKeyIfEmpty(HKCU, '{#UpdateProtocolKey}');
  end;
  if OwnsActivation(IconTarget, ActivationIcon, ActivationUninstall) then
  begin
    RemoveOwnedValue('{#UpdateAppIdKey}', 'DisplayName', '秒启工具箱');
    RemoveOwnedValue('{#UpdateAppIdKey}', 'IconUri', IconTarget);
    RegDeleteKeyIfEmpty(HKCU, '{#UpdateAppIdKey}');
  end;
end;

function OwnsInstalledFile(I: Integer): Boolean;
begin
  if Files[I].Kind = ExternalCli then
    Result := (Files[I].Digest <> '') and CheckCliOwnership and (CliMatchedDigest = Files[I].Digest)
  else
    Result := FileExists(Files[I].Path) and ((PayloadAttributes(Files[I].Path) and $410) = 0) and
      (DigestOf(Files[I].Path) = Files[I].Digest);
end;

procedure RemoveInstalledFiles;
var
  I: Integer;
  Size: Int64;
  Path, Parent, Target, Uninstaller, Marker, PreflightPending, RegisteredCli: String;
  ProtocolTarget, IconTarget: String;
  CliWritable: Boolean;
begin
  CliWritable := False;
  Marker := ActiveDir + '\.jchtools-cli-pending';
  RegisteredCli := ExistingValue('{#InstallLocationKey}', CliOwnerValue);
  InspectActivation(ProtocolTarget, IconTarget);
  ApplyAutostart('check-uninstall');
  // 先核实全部文件占用，再改变任何入口或删除文件。
  for I := 0 to GetArrayLength(Files) - 1 do
    if OwnsInstalledFile(I) then
    begin
      CheckWritableFile(Files[I].Path);
      if Files[I].Kind = ExternalCli then
      begin
        PreflightPending := CliMatchedPending;
        if PreflightPending <> '' then CheckWritableFile(Marker);
        CliWritable := True;
      end;
    end;
  ApplyAutostart('uninstall');
  RemoveActivation;
#ifndef ReviewRemediationRoot
  Target := ActiveDir + '\' + DesktopExe;
  Uninstaller := ExpandConstant('{uninstallexe}');
  for I := 0 to 64 do RetireShortcut(StartLinkCandidate(I), Target);
  RetireShortcut(DesktopLink, Target);
  RetireShortcut(QuickLink, Target);
  RetireShortcut(OldMainLink, Target);
  RetireShortcut(OldDesktopLink, Target);
  RetireShortcut(OldQuickLink, Target);
  RetireShortcut(UninstallLink, Uninstaller);
  RetireShortcut(OldUninstallLink, Uninstaller);
  RemoveDir(ExtractFileDir(MainLink));
  RemoveDir(ExtractFileDir(OldMainLink));
#endif
  for I := 0 to GetArrayLength(Files) - 1 do
  begin
    Path := Files[I].Path;
    if ((Files[I].Kind <> ExternalCli) or CliWritable) and OwnsInstalledFile(I) then
    begin
      if not DeleteFile(Path) then RaiseException('无法移除本安装文件：' + Path);
      Log('已移除本安装文件：' + Path);
      if (Files[I].Kind = ExternalCli) and
        SameInstallPath(ExistingValue('{#InstallLocationKey}', 'InstallDir'), ActiveDir) then
      begin
        if (PreflightPending <> '') and (CliMatchedPending = PreflightPending) and
          FileSize64(Marker, Size) and (Size = Length(PreflightPending)) and (ReadMarker(Marker) = PreflightPending) then
        begin
          if not DeleteFile(Marker) then RaiseException('无法移除本安装命令待处理记录：' + Marker);
          Log('已移除本安装命令待处理记录：' + Marker);
        end;
      end;
    end
    else if ((Files[I].Kind = PayloadFile) or (Files[I].Kind = ExternalCli) or (Files[I].Kind = InstallMarker)) and FileExists(Path) then
      Log('保留内容已变更或来源不明的文件：' + Path);
  end;
  for I := 0 to GetArrayLength(Files) - 1 do
    if Files[I].Kind = PayloadFile then
    begin
      Parent := ExtractFileDir(Files[I].Path);
      while not SameInstallPath(Parent, ActiveDir) and RemoveDir(Parent) do Parent := ExtractFileDir(Parent);
    end;
  // 文件归属与登记归属独立：外部文件已变更也要收回属于本安装的登记。
  if (RegisteredCli <> '') and ValueMatches('{#InstallLocationKey}', 'InstallDir', ActiveDir) then
    RemoveOwnedValue('{#InstallLocationKey}', CliOwnerValue, RegisteredCli);
  RemoveOwnedValue('{#InstallLocationKey}', 'InstallDir', ActiveDir);
  RegDeleteKeyIfEmpty(HKCU, '{#InstallLocationKey}');
  RemoveDir(ActiveDir);
end;

function InitializeUninstall: Boolean;
begin
  StartAttempt;
  Result := True;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  Failure: String;
  CliOwned: Boolean;
begin
  if CurUninstallStep = usDone then Log('卸载完成：' + Attempt);
  if CurUninstallStep <> usUninstall then Exit;
  try
    ResolveInstall(ExpandConstant('{app}'), True);
    // 旧根可能仍保留回退材料；维护控制器持锁核对编号目录的切换回执和部署记录。
    if FileOrDirExists(ActiveDir + '\' + TxDirName + '\unfinished') or
      (not SameInstallPath(ActiveDir, InstallRoot) and
       FileOrDirExists(InstallRoot + '\' + TxDirName + '\unfinished') and
       ((PayloadAttributes(ActiveDir + '\update-installed') and $410) <> 0)) then
      RaiseException('安装还未恢复完整，请先用同一安装包修复，再重新卸载。');
    PreviousDir := ActiveDir;
    ReadEntryOrigin(ActiveDir, EntryRoot, EntryDir, EntryUninstaller);
    CliOwned := CheckCliOwnership;
    Failure := BeginLease(True, CliOwned);
    if Failure <> '' then RaiseException(Failure);
    // 常驻后台退出时可能刚补齐命令；用停机后的归属复核进程并固定删除摘要。
    CliOwned := CheckCliOwnership;
    CliRemovalDigest := CliMatchedDigest;
    VerifyUninstallProcesses(CliOwned);
    BuildFilePlan;
    RemoveInstalledFiles;
  except
    Failure := '卸载未完成。请等待任务结束，从托盘正常退出并关闭 OCR 调用后重试。' + #13#10 +
      GetExceptionMessage + #13#10 + '卸载日志：' + ExpandConstant('{log}');
    Log(Failure);
    SuppressibleMsgBox(Failure, mbError, MB_OK, IDOK);
    Abort;
  end;
end;

procedure DeinitializeUninstall;
begin
  ReleaseLease;
end;
