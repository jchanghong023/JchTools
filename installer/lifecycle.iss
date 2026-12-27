const
  ReceiptPrefix = '/JchUpdateDiagnostic=';
  ParentPrefix = '/JchUpdateParent=';
  LeasePrefix = '/JchUpdateLease=';
  SourcePrefix = '/JchUpdateSource=';
  InstallSourcePrefix = '/JchInstallSource=';
var
  PublicSource, WorkerDir, ShortLocation, OriginalRoot: String;
  Installed, RootReady, DeployDiskFull, StrictRoot: Boolean;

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
  Arg, Parent, Receipt: String;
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
    else if Pos(InstallSourcePrefix, Arg) = 1 then OriginalRoot := Copy(Arg, Length(InstallSourcePrefix) + 1, Length(Arg))
    else if SameText(Arg, '/JchInstallStrictRoot') then StrictRoot := True
    else if SameText(Arg, '/FORCECLOSEAPPLICATIONS') or SameText(Arg, '/CLOSEAPPLICATIONS') or
      SameText(Arg, '/RESTARTAPPLICATIONS') or (Pos('/LOADINF=', Uppercase(Arg)) = 1) then Exit;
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

function SpaceShort(const Path: String; Required: Int64): Boolean;
var
  FreeBytes, TotalBytes: Int64;
begin
  Result := GetSpaceOnDisk64(Path, FreeBytes, TotalBytes) and (FreeBytes < Required);
  if Result then
  begin
    ShortLocation := Path;
    Log(Format('空间不足：位置=%s 可用=%d 需要=%d', [Path, FreeBytes, Required]));
  end;
end;

function SelectRoot(const Target: String): Boolean;
var
  Probe, TestFile: String;
  Reason, Handle: Integer;
  Written: Cardinal;
  Value: Byte;
begin
  Result := False;
  try
    InstallRoot := RequirePath(Target);
    if SameInstallPath(InstallRoot, ExtractFileDrive(InstallRoot) + '\') then Exit;
    CheckPathAncestors(InstallRoot);
    if not ForceDirectories(InstallRoot) then
    begin
      Reason := DLLGetLastError;
      Log(Format('安装位置不可用：位置=%s Windows=%d：%s', [InstallRoot, Reason, SysErrorMessage(Reason)]));
      if (Reason = 112) or (Reason = 39) then ShortLocation := InstallRoot;
      Exit;
    end;
    if SpaceShort(InstallRoot, ExpectedBytes) then Exit;
    Probe := InstallRoot + '\JchTools-update-' + IntToStr(InstallerPid) + IntToStr(Random(1000000000));
    if not CreateDir(Probe) then
    begin
      Reason := DLLGetLastError;
      Log(Format('无法创建暂存目录：位置=%s Windows=%d：%s', [Probe, Reason, SysErrorMessage(Reason)]));
      if (Reason = 112) or (Reason = 39) then ShortLocation := InstallRoot;
      Exit;
    end;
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
      Log(Format('安装位置无法写入文件：%s（Windows %d）', [Probe, Reason]));
      if (Reason = 112) or (Reason = 39) then ShortLocation := InstallRoot;
      RemoveDir(Probe);
      Exit;
    end;
    StageDir := Probe;
    ShortLocation := '';
    Result := True;
  except
    Log('更换安装位置：' + GetExceptionMessage);
  end;
end;

procedure InitializeWizard;
var
  Target, Fallback: String;
begin
  // 在原生空间检查和文件批次之前选择本轮独占的实际解包位置。
  Target := WizardDirValue;
  ActiveDir := Target;
  BuildFilePlan;
  RootReady := SelectRoot(Target);
#ifdef ReviewRemediationRoot
  Fallback := ExpandConstant('{#ReviewRemediationRoot}\alternative');
#else
  Fallback := ExpandConstant('{localappdata}\Programs\秒启工具箱');
#endif
  if not StrictRoot then
  begin
    if not RootReady and not SameInstallPath(Target, Fallback) then RootReady := SelectRoot(Fallback);
    if not RootReady then RootReady := SelectRoot(Fallback + '-' + IntToStr(InstallerPid));
#ifndef ReviewRemediationRoot
    if not RootReady then RootReady := SelectRoot(ExpandConstant('{localappdata}\秒启工具箱-') + IntToStr(InstallerPid));
    if not RootReady then RootReady := SelectRoot(ExpandConstant('{userappdata}\秒启工具箱-') + IntToStr(InstallerPid));
    if not RootReady then RootReady := SelectRoot(ExpandConstant('{userpf}\秒启工具箱-') + IntToStr(InstallerPid));
#endif
  end;
  if not RootReady then Exit;
  WizardForm.DirEdit.Text := InstallRoot;
  if OriginalRoot = '' then OriginalRoot := Target;
  ResolveUpgradeSource(OriginalRoot);
  ReadEntryOrigin(PreviousDir, EntryRoot, EntryDir, EntryUninstaller);
#ifdef ReviewRemediationRoot
  Cli := ExpandConstant('{#ReviewRemediationRoot}\WindowsApps\jchocr.exe');
#else
  Cli := ExpandConstant('{localappdata}\Microsoft\WindowsApps\jchocr.exe');
#endif
  RememberCli;
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  Failure, Requested, PreparedRoot, PreparedStage: String;
begin
  Result := '';
  NeedsRestart := False;
  if not RootReady then Abort;
  Requested := WizardDirValue;
  if not SameInstallPath(Requested, InstallRoot) then
  begin
    PreparedRoot := InstallRoot;
    PreparedStage := StageDir;
    if SelectRoot(Requested) then RemoveDir(PreparedStage)
    else
    begin
      InstallRoot := PreparedRoot;
      StageDir := PreparedStage;
    end;
    WizardForm.DirEdit.Text := InstallRoot;
    ResolveUpgradeSource(Requested);
    ReadEntryOrigin(PreviousDir, EntryRoot, EntryDir, EntryUninstaller);
    RememberCli;
  end;
  WriteMarker(WorkerDir + 'deployment-root', InstallRoot);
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
    if (Suffix <> '') and (Pos('"', Suffix) = 0) and (Pos(#10, Suffix) = 0) and (Pos(#13, Suffix) = 0) then
      try
        if Exec(BundledController, '--installer-transaction ' + AddQuotes(Journal) + ' ' + AddQuotes(Suffix),
          ExpandConstant('{tmp}'), SW_HIDE, ewWaitUntilTerminated, Decision) then
          Log(Format('旧回退材料判定：尝试=%s 结果=%d', [Attempt, Decision]));
      except
        Log('无法判定旧回退材料：' + GetExceptionMessage);
      end;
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
  DeployDiskFull := False;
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
      if (Code = 112) or (Candidate = 'disk_full') then
      begin
        DeployDiskFull := True;
        Candidate := '';
        Log(Format('整包发布报告磁盘空间不足：尝试=%s 模式=%s 结果=%d', [Attempt, Mode, Code]));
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
  PublishEntries;
  Installed := FileExists(ActiveDir + '\' + DesktopExe) and
    ValueMatches('{#InstallLocationKey}', 'InstallDir', ActiveDir);
#ifndef ReviewRemediationRoot
  Installed := Installed and ShortcutHasTarget(VerifiedMainLink, ActiveDir + '\' + DesktopExe) and
    WriteMarker(WorkerDir + 'verified-start-link', VerifiedMainLink);
#endif
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if CurStep <> ssPostInstall then Exit;
  try
    ActivatePackage;
  except
    Log('本轮未核实新版入口：' + GetExceptionMessage);
  end;
  ReleaseLease;
  if Installed then
  begin
    if (not IsolatedInstall and CanLaunch) or WriteMarker(WorkerDir + 'no-launch', Attempt) then
      WriteMarker(WorkerDir + 'installed.result', ActiveDir + '\' + DesktopExe);
  end;
end;

procedure DeinitializeSetup;
begin
  ReleaseLease;
  // 只有明确的磁盘空间不足证据才写入空间错误；其他失败不据此推断。
  if not Installed then
  begin
    if DeployDiskFull then
    begin
      WriteMarker(WorkerDir + 'disk-volume', ExpandConstant('{tmp}'));
      WriteMarker(WorkerDir + 'installed.result', 'temporary_disk_full');
    end
    else if ShortLocation <> '' then
    begin
      WriteMarker(WorkerDir + 'disk-volume', ShortLocation);
      WriteMarker(WorkerDir + 'installed.result', 'disk_full');
    end
    else if not RootReady then WriteMarker(WorkerDir + 'installed.result', 'destination_unwritable');
  end;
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
  if (ProtocolTarget <> '') and (SameText(ProtocolTarget, ActivationCommand(ActiveDir)) or
    ((EntryDir <> '') and (SameText(ProtocolTarget, ActivationCommand(EntryDir)) or
    SameText(ProtocolTarget, ActivationCommand(EntryRoot))))) then
  begin
    RemoveOwnedValue('{#UpdateProtocolKey}', '', 'URL:秒启工具箱更新');
    RemoveOwnedValue('{#UpdateProtocolKey}', 'URL Protocol', '');
    RemoveOwnedValue(Protocol, '', ProtocolTarget);
    RegDeleteKeyIfEmpty(HKCU, Protocol);
    RegDeleteKeyIfEmpty(HKCU, '{#UpdateProtocolKey}\shell\open');
    RegDeleteKeyIfEmpty(HKCU, '{#UpdateProtocolKey}\shell');
    RegDeleteKeyIfEmpty(HKCU, '{#UpdateProtocolKey}');
  end;
  if (IconTarget <> '') and (SameText(IconTarget, ActiveDir + '\' + DesktopExe) or
    ((EntryDir <> '') and (SameText(IconTarget, EntryDir + '\' + DesktopExe) or
    SameText(IconTarget, EntryRoot + '\' + DesktopExe)))) then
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
    if FileExists(InstallRoot + '\' + TxDirName + '\unfinished') then
      RaiseException('安装还未恢复完整，请先用同一安装包修复，再重新卸载。');
    PreviousDir := ActiveDir;
    ReadEntryOrigin(ActiveDir, EntryRoot, EntryDir, EntryUninstaller);
    CliOwned := CheckCliOwnership;
    CliRemovalDigest := CliMatchedDigest;
    Failure := BeginLease(True, CliOwned);
    if Failure <> '' then RaiseException(Failure);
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
