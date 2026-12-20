const
  ReceiptPrefix = '/JchUpdateDiagnostic=';
  ParentPrefix = '/JchUpdateParent=';
  LeasePrefix = '/JchUpdateLease=';
var
  PostInstallFailed, PrepareFailed: Boolean;

procedure StartAttempt;
begin
  InstallerPid := GetInstallerPid;
  Attempt := IntToStr(InstallerPid) + '-' + GetDateTimeString('yyyymmddhhnnss', '-', ':') +
    '-' + IntToStr(Random(1000000000));
  ReceiptResult := 'not_started';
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
  Arg, Parent: String;
begin
  StartAttempt;
  Result := False;
  for I := 1 to ParamCount do
  begin
    Arg := ParamStr(I);
    if SameText(Arg, '/JchUpdate') then AppUpdate := True
    else if Pos(ReceiptPrefix, Arg) = 1 then
      ReceiptId := Copy(Arg, Length(ReceiptPrefix) + 1, Length(Arg))
    else if Pos(ParentPrefix, Arg) = 1 then
      Parent := Copy(Arg, Length(ParentPrefix) + 1, Length(Arg))
    else if Pos(LeasePrefix, Arg) = 1 then
      HandoffDir := Copy(Arg, Length(LeasePrefix) + 1, Length(Arg))
    // 不准经原生选项或响应文件重新打开 Restart Manager 的强制关闭路径。
    else if SameText(Arg, '/FORCECLOSEAPPLICATIONS') or SameText(Arg, '/CLOSEAPPLICATIONS') or
      SameText(Arg, '/RESTARTAPPLICATIONS') or (Pos('/LOADINF=', Uppercase(Arg)) = 1) then
    begin
      Log('拒绝由命令行切换维护策略。');
      Exit;
    end;
  end;
  if HexAttempt(ReceiptId) then Attempt := ReceiptId else ReceiptId := '';
  LauncherPid := StrToIntDef(Parent, 0);
  if ((Parent <> '') or (HandoffDir <> '')) and
    ((not AppUpdate) or (ReceiptId = '') or (LauncherPid <= 0) or (HandoffDir = '')) then
  begin
    ReceiptResult := 'policy_rejected';
    WriteReceipt;
    Exit;
  end;
#ifndef ReviewRemediationRoot
  if AppUpdate and WizardSilent then
  begin
    ReceiptResult := 'policy_rejected';
    WriteReceipt;
    Exit;
  end;
#endif
  Result := True;
end;

procedure InitializeWizard;
var
  Failure: String;
begin
  // 新前台等待安装器接受本次交接，接受以前不能等待 GUI 先退出。
  if LauncherPid = 0 then Exit;
  ReceiptResult := 'install_root_mismatch';
  ResolveInstall(WizardDirValue, False);
  ReceiptResult := 'maintenance_failed';
  HandoffDir := RequirePath(HandoffDir);
  if not DirExists(HandoffDir) or
    not SameInstallPath(ExtractFileDir(HandoffDir), ExtractFileDir(RequirePath(ExpandConstant('{srcexe}')))) or
    (ExtractFileName(HandoffDir) <> 'handoff-' + ReceiptId) then
    RaiseException('本轮更新的交接目录不匹配，请返回程序重新发起。');
  CliOwned := CheckCliOwnership(True);
  Failure := BeginLease(False, CliOwned);
  if Failure <> '' then RaiseException(Failure);
  ReceiptResult := 'not_started';
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  I: Integer;
  AcceptedRoot, AcceptedProgramDir: String;
begin
  Result := '';
  NeedsRestart := False;
  if PrepareFailed then
  begin
    Result := '上一次预检未通过。请关闭向导，处理阻塞原因后重新发起安装。';
    Exit;
  end;
  try
    AcceptedRoot := InstallRoot;
    AcceptedProgramDir := ActiveDir;
    ReceiptResult := 'install_root_mismatch';
    ResolveInstall(ExpandConstant('{app}'), False);
    if LeaseAccepted and (not SameInstallPath(InstallRoot, AcceptedRoot) or not SameInstallPath(ActiveDir, AcceptedProgramDir)) then
      RaiseException('定位与本轮已接手的安装不一致，请返回程序重新发起。');
    ReceiptResult := 'install_directory_denied';
    if not ForceDirectories(ActiveDir) then RaiseException('无法建立本次程序目录：' + ActiveDir);
    ReceiptResult := 'cli_preparation_failed';
    Journal := InstallRoot + '\' + TxDirName;
    // 中断后的 CLI 可能已经写新文件但尚未登记，恢复原快照后再确认所有入口。
    if not FileExists(Journal + '\unfinished') then CliOwned := CheckCliOwnership(True)
    else CliOwned := FileExists(Cli);
    ReceiptResult := 'maintenance_failed';
    Result := BeginLease(False, CliOwned);
    if Result <> '' then RaiseException(Result);
    VerifyReleasedProcesses(False, CliOwned);
    ReceiptResult := 'program_directory_failed';
    BuildFilePlan(False);
    BuildValuePlan;
    RecoverJournal;
    ResolveInstall(ExpandConstant('{app}'), False);
    BuildFilePlan(False);
    BuildValuePlan;
    GuardActivationIdentity;
    CliOwned := CheckCliOwnership(True);
    SelectedDesktop := WizardIsTaskSelected('desktopicon');
    SelectedQuickLaunch := WizardIsTaskSelected('quicklaunchicon');
    for I := 0 to GetArrayLength(Files) - 1 do
    begin
      if not ExistingInstall and (Files[I].Kind <> ShortcutFile) and FileExists(Files[I].Path) then
        RaiseException('安装目标已有未登记的文件，未覆盖：' + Files[I].Path);
      if not ((Files[I].Kind = ExternalCli) and ReuseCli) then CheckWritableFile(Files[I].Path);
    end;
    CreateJournal;
    ReceiptResult := 'prepared_but_incomplete';
  except
    Result := '本次未确认安装。' + #13#10 + GetExceptionMessage + #13#10 +
      '如仍有任务，请等待结束并从托盘正常退出后重试。安装日志：' + ExpandConstant('{log}');
    Log(Result);
    PrepareFailed := True;
    if SnapshotStaged and not SnapshotActive then CleanJournal;
    ReleaseLease;
  end;
end;

procedure ReportInstallFailure(const Failure: String);
var MessageText: String;
begin
  PostInstallFailed := True;
  ReceiptResult := 'postinstall_incomplete';
  CanLaunch := False;
  MessageText := '本次安装未确认完成：' + Failure;
  try
    if SnapshotActive then
      if RestoreJournal then MessageText := MessageText + #13#10 + '已恢复原程序与入口。'
      else MessageText := MessageText + #13#10 + '原安装恢复未完成，请保留回退目录，用同一安装包重试。';
  except
    MessageText := MessageText + #13#10 + '回退未确认：' + GetExceptionMessage;
  end;
  ReleaseLease;
  CanLaunch := False;
  MessageText := MessageText + #13#10 + '安装日志：' + ExpandConstant('{log}');
  Log(MessageText);
  SuppressibleMsgBox(MessageText, mbError, MB_OK, IDOK);
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  RootRecord, NativeUninstaller: String;
begin
  if CurStep = ssInstall then
  begin
    RequireLiveLease;
    ReceiptResult := 'install_incomplete';
  end;
  if CurStep <> ssPostInstall then Exit;
  // Inno 先完成文件批次和原生卸载项，再核实实际结果并发布自有入口。
  // 不能以 Inno 的跳过按钮或异常被向导捕获当作提交成功。
  ReceiptResult := 'postinstall_incomplete';
  try
    RequireLiveLease;
    RootRecord := ExistingValue('{#UninstallKey}', 'InstallLocation');
    NativeUninstaller := ExpandConstant('{uninstallexe}');
    if (RootRecord = '') or not SameInstallPath(RequirePath(RootRecord), InstallRoot) or
      not ValueMatches('{#UninstallKey}', 'DisplayVersion', '{#Version}') or
      not SameInstallPath(UnquotedExecutable(ExistingValue('{#UninstallKey}', 'UninstallString')), NativeUninstaller) or
      not FileExists(NativeUninstaller) then RaiseException('未核实系统卸载入口指向本次安装。');
    PublishEntries;
    if not WriteMarker(Journal + '\committed', '{#PackageSuffix}') then
      RaiseException('无法确认提交终态。');
    InstallCommitted := True;
    SnapshotActive := False;
    CleanJournal;
    if FileExists(Journal + '\unfinished') then
    begin
      PostInstallFailed := True;
      Log('新版本已提交但启动屏障仍存在；下次运行同一安装包只清理已提交记录。');
      SuppressibleMsgBox('新版本文件已就绪，但无法解除维护限制。请关闭当前向导并使用同一安装包重试。' + #13#10 +
        '安装日志：' + ExpandConstant('{log}'), mbError, MB_OK, IDOK);
    end
    else
      ReceiptResult := 'completed';
    ReleaseLease;
    if PostInstallFailed then CanLaunch := False;
  except
    ReportInstallFailure(GetExceptionMessage);
  end;
end;

procedure CurPageChanged(CurPageID: Integer);
begin
  if AppUpdate and (CurPageID = wpReady) then
    WizardForm.PageDescriptionLabel.Caption := '请确认安装；如仍有工作或无法核实，安装不会继续。';
  if (CurPageID = wpFinished) and PostInstallFailed then
  begin
    WizardForm.FinishedHeadingLabel.Caption := '安装未完成';
    WizardForm.FinishedLabel.Caption := '请查看错误提示和安装日志；若原安装未恢复，请使用同一安装包恢复。';
  end;
end;

function GetCustomSetupExitCode: Integer;
begin
  Result := 0;
  if PostInstallFailed or not InstallCommitted then Result := 4;
end;

procedure DeinitializeSetup;
begin
  if SnapshotActive and not InstallCommitted and not PostInstallFailed then
    ReportInstallFailure('安装未到达提交终态。');
  ReleaseLease;
  WriteReceipt;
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

procedure RemoveActivation;
var Protocol: String;
begin
  Protocol := '{#UpdateProtocolKey}\shell\open\command';
  if ValueMatches(Protocol, '', ActivationCommand(ActiveDir)) then
  begin
    RemoveOwnedValue('{#UpdateProtocolKey}', '', 'URL:秒启工具箱更新');
    RemoveOwnedValue('{#UpdateProtocolKey}', 'URL Protocol', '');
    RemoveOwnedValue(Protocol, '', ActivationCommand(ActiveDir));
    RegDeleteKeyIfEmpty(HKCU, Protocol);
    RegDeleteKeyIfEmpty(HKCU, '{#UpdateProtocolKey}\shell\open');
    RegDeleteKeyIfEmpty(HKCU, '{#UpdateProtocolKey}\shell');
    RegDeleteKeyIfEmpty(HKCU, '{#UpdateProtocolKey}');
  end;
  if ValueMatches('{#UpdateAppIdKey}', 'IconUri', ActiveDir + '\' + DesktopExe) then
  begin
    RemoveOwnedValue('{#UpdateAppIdKey}', 'DisplayName', '秒启工具箱');
    RemoveOwnedValue('{#UpdateAppIdKey}', 'IconUri', ActiveDir + '\' + DesktopExe);
    RegDeleteKeyIfEmpty(HKCU, '{#UpdateAppIdKey}');
  end;
end;

function OwnsInstalledFile(I: Integer): Boolean;
begin
  Result := FileExists(Files[I].Path) and ((PayloadAttributes(Files[I].Path) and $410) = 0) and
    ((((Files[I].Kind = PayloadFile) or (Files[I].Kind = InstallMarker)) and
      (DigestOf(Files[I].Path) = Files[I].Digest)) or
      ((Files[I].Kind = ExternalCli) and CliOwned));
end;

procedure RemoveInstalledFiles;
var
  I: Integer;
  Path, Parent, Target, Uninstaller: String;
begin
  // 先核实全部文件占用，再改变任何入口或删除文件。
  for I := 0 to GetArrayLength(Files) - 1 do
    if OwnsInstalledFile(I) then CheckWritableFile(Files[I].Path);
  ApplyAutostart('uninstall');
  RemoveActivation;
#ifndef ReviewRemediationRoot
  Target := ActiveDir + '\' + DesktopExe;
  Uninstaller := ExpandConstant('{uninstallexe}');
  RetireShortcut(MainLink, Target);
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
    if OwnsInstalledFile(I) then
    begin
      if not DeleteFile(Path) then RaiseException('无法移除本安装文件：' + Path);
      Log('已移除本安装文件：' + Path);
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
  RemoveOwnedValue('{#InstallLocationKey}', CliOwnerValue, '{#CliDigest}');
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
var Failure: String;
begin
  if CurUninstallStep = usDone then Log('卸载完成：' + Attempt);
  if CurUninstallStep <> usUninstall then Exit;
  try
    ResolveInstall(ExpandConstant('{app}'), True);
    if FileExists(InstallRoot + '\' + TxDirName + '\unfinished') then
      RaiseException('安装还未恢复完整，请先用同一安装包修复，再重新卸载。');
    CliOwned := CheckCliOwnership(False);
    Failure := BeginLease(True, CliOwned);
    if Failure <> '' then RaiseException(Failure);
    VerifyReleasedProcesses(True, CliOwned);
    BuildFilePlan(True);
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
