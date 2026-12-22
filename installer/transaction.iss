const
  PayloadFile = 0;
  ExternalCli = 1;
  InstallMarker = 2;
type
  TTrackedFile = record
    Path, Digest: String;
    Kind: Integer;
  end;
var
  Files: array of TTrackedFile;
  SelectedDesktop, SelectedQuickLaunch: Boolean;
  CliRemovalDigest, CliMatchedDigest, CliMatchedOwner, CliMatchedPending: String;
  UninstallLink, MainLink, DesktopLink, QuickLink: String;
  OldUninstallLink, OldMainLink, OldDesktopLink, OldQuickLink: String;
  ExpectedBytes: Int64;
  PriorCli: String;

function DigestOf(const Path: String): String;
begin
  Result := '';
  if FileExists(Path) then Result := Lowercase(GetSHA256OfFile(Path));
end;

procedure AddFile(const Path, Digest: String; Kind: Integer);
var
  N: Integer;
begin
  N := GetArrayLength(Files);
  SetArrayLength(Files, N + 1);
  Files[N].Path := Path;
  Files[N].Digest := Lowercase(Digest);
  Files[N].Kind := Kind;
end;

// 由同一编译输入生成校验和卸载清单，不枚举根目录的额外资产。
#define PayloadHandle
#define FoundEntry
#define PayloadPrefix ""
#sub EmitPayloadFile
  #define private EntryName FindGetFileName(PayloadHandle)
  #define private RelativeName PayloadPrefix + EntryName
  #if EntryName != "." && EntryName != ".."
    #if DirExists(AddBackslash(SourceDir) + RelativeName)
      #define private ParentPrefix PayloadPrefix
      #define private ParentHandle PayloadHandle
      #expr PayloadPrefix = RelativeName + "\"
      #call EmitPayloadFiles
      #expr PayloadHandle = ParentHandle
      #expr PayloadPrefix = ParentPrefix
    #else
    ExpectedBytes := ExpectedBytes + {#FileSize(AddBackslash(SourceDir) + RelativeName)};
    AddFile(Root + '{#StringChange(RelativeName, "'", "''")}', '{#GetSHA256OfFile(AddBackslash(SourceDir) + RelativeName)}', PayloadFile);
    #endif
  #endif
#endsub
#sub EmitPayloadFiles
  #expr PayloadHandle = FindFirst(AddBackslash(SourceDir) + PayloadPrefix + "*", faAnyFile & ~faHidden)
  #if PayloadHandle
    #for {FoundEntry = 1; FoundEntry; FoundEntry = FindNext(PayloadHandle)} EmitPayloadFile
    #call FindClose(PayloadHandle)
  #endif
#endsub

procedure BuildFilePlan;
var
  Root, Group, OldGroup, Desktop, QuickLaunch: String;
begin
  SetArrayLength(Files, 0);
  // 先处理外部命令，删除前仍需核对程序目录中的命令和待处理记录。
  AddFile(Cli, CliRemovalDigest, ExternalCli);
  Root := AddBackslash(ActiveDir);
  ExpectedBytes := {#FileSize("..\resources\app.ico")} + {#FileSize("close-installed-processes.ps1")};
  #call EmitPayloadFiles
  AddFile(Root + 'app-{#PackageSuffix}.ico', '{#GetSHA256OfFile("..\resources\app.ico")}', PayloadFile);
  AddFile(Root + 'close-installed-processes.ps1', '{#GetSHA256OfFile("close-installed-processes.ps1")}', PayloadFile);
  AddFile(Root + 'update-installed', '{#GetSHA256OfString("")}', InstallMarker);
#ifndef ReviewRemediationRoot
  Group := ExpandConstant('{userprograms}\秒启工具箱\');
  OldGroup := ExpandConstant('{userprograms}\JchTools\');
  Desktop := ExpandConstant('{autodesktop}\');
  QuickLaunch := ExpandConstant('{userappdata}\Microsoft\Internet Explorer\Quick Launch\');
  MainLink := Group + '秒启工具箱.lnk';
  UninstallLink := Group + '卸载秒启工具箱.lnk';
  DesktopLink := Desktop + '秒启工具箱.lnk';
  QuickLink := QuickLaunch + '秒启工具箱.lnk';
  OldMainLink := OldGroup + 'JchTools.lnk';
  OldUninstallLink := OldGroup + '卸载 JchTools.lnk';
  OldDesktopLink := Desktop + 'JchTools.lnk';
  OldQuickLink := QuickLaunch + 'JchTools.lnk';
#endif
end;

function ShortcutHasTarget(const Path, Target: String): Boolean;
var
  Shell, Link: Variant;
  Actual, Arguments: String;
begin
  Result := False;
  if not FileExists(Path) then Exit;
  if (PayloadAttributes(Path) and $410) <> 0 then Exit;
  Shell := CreateOleObject('WScript.Shell');
  Link := Shell.CreateShortcut(Path);
  Actual := Link.TargetPath;
  Arguments := Link.Arguments;
  Result := (Actual <> '') and SameInstallPath(Actual, Target) and
    ((Arguments = '') or ((ExtractFileName(Target) <> DesktopExe) and SameText(Arguments, '/LOG')));
end;

function OwnsShortcut(const Path, Target: String): Boolean;
var
  EntryRoot: String;
begin
  Result := ShortcutHasTarget(Path, Target);
  if Result or (PreviousDir = '') then Exit;
  if not SameText(ExtractFileName(Target), DesktopExe) then
  begin
    if (PreviousRoot <> '') and (OldUninstaller <> '') then
      Result := ShortcutHasTarget(Path, OldUninstaller);
    Exit;
  end;
  Result := ShortcutHasTarget(Path, PreviousDir + '\' + DesktopExe);
  EntryRoot := PreviousRoot;
  // 卸载路径继续使用其已核实的安装根。
  if EntryRoot = '' then EntryRoot := InstallRoot;
  if not Result and not SameInstallPath(EntryRoot, PreviousDir) then
    Result := ShortcutHasTarget(Path, EntryRoot + '\' + DesktopExe);
end;

procedure UpdateShortcut(const Path, Target, Icon: String);
var
  Created, Parameters: String;
begin
  if FileExists(Path) and not OwnsShortcut(Path, Target) then
    RaiseException('快捷方式已被其他程序占用：' + Path);
  if not ForceDirectories(ExtractFileDir(Path)) then RaiseException('无法创建快捷方式目录：' + Path);
  Parameters := '';
  if Path = UninstallLink then Parameters := '/LOG';
  Created := CreateShellLink(Path, '', Target, Parameters, ExtractFileDir(Target), Icon, 0, SW_SHOWNORMAL);
  if (Created = '') or not ShortcutHasTarget(Path, Target) then RaiseException('快捷方式未写入正确目标：' + Path);
  Log('已核实快捷方式：' + Path + ' → ' + Target);
end;

procedure RetireShortcut(const Path, Target: String);
begin
  if OwnsShortcut(Path, Target) and not DeleteFile(Path) then
    RaiseException('无法移除本安装旧快捷方式：' + Path);
end;

procedure PublishShortcut(const Path, Target, Icon: String; Enabled: Boolean);
begin
  try
    if Enabled then UpdateShortcut(Path, Target, Icon)
    else RetireShortcut(Path, Target);
  except
    Log('保留原快捷方式：' + Path + '：' + GetExceptionMessage);
  end;
end;

procedure UpdateShortcuts;
var
  Target, Icon, Uninstaller: String;
begin
#ifndef ReviewRemediationRoot
  Target := ActiveDir + '\' + DesktopExe;
  Icon := ActiveDir + '\app-{#PackageSuffix}.ico';
  Uninstaller := ExpandConstant('{uninstallexe}');
  PublishShortcut(MainLink, Target, Icon, True);
  PublishShortcut(UninstallLink, Uninstaller, '', True);
  PublishShortcut(DesktopLink, Target, Icon, SelectedDesktop);
  PublishShortcut(QuickLink, Target, Icon, SelectedQuickLaunch);
  PublishShortcut(OldMainLink, Target, '', False);
  PublishShortcut(OldUninstallLink, Uninstaller, '', False);
  PublishShortcut(OldDesktopLink, Target, '', False);
  PublishShortcut(OldQuickLink, Target, '', False);
#endif
end;

function ActivationCommand(const Dir: String): String;
begin
  Result := '"' + Dir + '\' + DesktopExe + '" --update-activation "%1"';
end;

procedure GuardActivationIdentity(Protocol: Boolean);
var
  Target: String;
begin
  if Protocol then
  begin
    if RegistryKeyMissing('{#UpdateProtocolKey}') then Exit;
    Target := ExistingValue('{#UpdateProtocolKey}\shell\open\command', '');
    if SameText(Target, ActivationCommand(ActiveDir)) then Exit;
    if (PreviousDir <> '') and (SameText(Target, ActivationCommand(PreviousDir)) or
      SameText(Target, ActivationCommand(PreviousRoot))) then Exit;
    RaiseException('更新通知协议已有其他归属，未接管现有入口。');
  end;
  if RegistryKeyMissing('{#UpdateAppIdKey}') then Exit;
  Target := ExistingValue('{#UpdateAppIdKey}', 'IconUri');
  if SameText(Target, ActiveDir + '\' + DesktopExe) then Exit;
  if (PreviousDir <> '') and (SameText(Target, PreviousDir + '\' + DesktopExe) or
    SameText(Target, PreviousRoot + '\' + DesktopExe)) then Exit;
  RaiseException('更新通知标识已有其他归属，未接管现有入口。');
end;

function LegacyCliOwnership: Boolean;
var
  LogFile, ControllerParams: String;
  Code: Integer;
begin
  Result := False;
  if (OldUninstaller = '') or not FileExists(OldUninstaller) or
    (ExistingValue('{#InstallLocationKey}', 'InstallDir') = '') then Exit;
  LogFile := ChangeFileExt(OldUninstaller, '.dat');
  ControllerParams := '--installer-legacy-cli ' + AddQuotes(LogFile) + ' ' +
    AddQuotes('{#AppIdentifier}') + ' ' + AddQuotes(Cli) + ' ' + AddQuotes(ActiveDir);
  if not Exec(BundledController, ControllerParams, ExpandConstant('{tmp}'), SW_HIDE,
    ewWaitUntilTerminated, Code) then RaiseException('无法核实旧版 OCR 命令归属：' + SysErrorMessage(Code));
  Log(Format('旧卸载清单核实：尝试=%s 文件=%s 命令=%s 结果=%d', [Attempt, LogFile, Cli, Code]));
  Result := Code = 0;
end;

function CheckCliOwnership(Installing: Boolean): Boolean;
var
  Sha, Registered, RegisteredDigest, NewDigest, Source, Marker, Pending: String;
  Size: Int64;
begin
  Result := False;
  CliMatchedDigest := '';
  CliMatchedOwner := '';
  CliMatchedPending := '';
  if not FileExists(Cli) then
  begin
    if Installing and (FileOrDirExists(Cli) or (PayloadAttributes(Cli) <> $FFFFFFFF)) then
      RaiseException('WindowsApps 中存在无法确认归属的 OCR 命令。');
    Exit;
  end;
  if (PayloadAttributes(Cli) and $410) = 0 then
  begin
    Registered := ExistingValue('{#InstallLocationKey}', CliOwnerValue);
    RegisteredDigest := Lowercase(Registered);
    if Installing then
    begin
      Sha := DigestOf(Cli);
      Result := ExistingInstall and (Sha <> '') and (Sha = RegisteredDigest);
      // 没有摘要的旧版只认可其 AppId 的旧卸载清单确认由原安装创建的固定入口。
      // 不运行未知命令，不覆盖别名、未经登记的副本或已与摘要失配的命令。
      if ExistingInstall and (RegisteredDigest = '') then Result := LegacyCliOwnership;
    end
    else
    begin
      if not ExistingInstall or (Length(RegisteredDigest) <> 64) or
        not SameInstallPath(ExistingValue('{#InstallLocationKey}', 'InstallDir'), ActiveDir) then Exit;
      CheckPathAncestors(ExtractFileDir(Cli));
      NewDigest := Lowercase('{#CliDigest}');
      Pending := '';
      if RegisteredDigest <> NewDigest then
      begin
        // 升级尚未替换命令：旧摘要必须有登记，新摘要必须与本卸载器的包及实际载荷一致。
        CheckPathAncestors(ActiveDir);
        Source := ActiveDir + '\jchocr.exe';
        Marker := ActiveDir + '\.jchtools-cli-pending';
        Pending := RegisteredDigest + ':' + NewDigest;
        if not FileSize64(Marker, Size) or (Size <> Length(Pending)) or (ReadMarker(Marker) <> Pending) or
          ((PayloadAttributes(Source) and $410) <> 0) or (DigestOf(Source) <> NewDigest) then Exit;
      end;
      if ((PayloadAttributes(Cli) and $410) <> 0) or (DigestOf(Cli) <> RegisteredDigest) then Exit;
      CliMatchedDigest := RegisteredDigest;
      CliMatchedOwner := Registered;
      CliMatchedPending := Pending;
      Result := True;
    end;
  end;
  if Installing and not Result then RaiseException('WindowsApps 的 jchocr.exe 不是本安装的已知命令，未覆盖。');
end;

procedure ApplyAutostart(const Mode: String);
var
  Params, SourceDir, SourceRoot: String;
  Code: Integer;
begin
  SourceDir := PreviousDir;
  SourceRoot := PreviousRoot;
  if SourceDir = '' then SourceDir := '-';
  if SourceRoot = '' then SourceRoot := '-';
  Params := '--maintenance-autostart ' + Mode + ' ' + AddQuotes(InstallRoot) + ' ' +
    AddQuotes(SourceDir) + ' ' + Attempt;
  if Mode = 'upgrade' then Params := Params + ' ' + AddQuotes(SourceRoot);
#ifdef ReviewRemediationRoot
  Params := Params + ' ' + AddQuotes('{#SnapRunKey}') + ' ' + AddQuotes('{#SnapApprovalKey}');
#endif
  if not Exec(ActiveDir + '\' + BackgroundHost, Params, ActiveDir, SW_HIDE, ewWaitUntilTerminated, Code) then
    RaiseException('无法核实后台登录启动项：' + SysErrorMessage(Code));
  Log(Format('后台登录启动核对：尝试=%s 模式=%s 结果=%d', [Attempt, Mode, Code]));
  if Code = 3 then
  begin
    if Mode = 'uninstall' then
    begin
      Log('保留不属于本安装的后台登录启动项。');
      Exit;
    end;
    RaiseException('后台登录启动项已有其他归属，未覆盖；请先处理冲突再重试。');
  end;
  if Code <> 0 then RaiseException(Format('后台登录启动项未获确认（退出码 %d）。', [Code]));
end;

procedure VerifyPackage;
var
  I: Integer;
begin
  for I := 0 to GetArrayLength(Files) - 1 do
    if Files[I].Kind = PayloadFile then
    begin
      CheckPathAncestors(ExtractFileDir(Files[I].Path));
      if ((PayloadAttributes(Files[I].Path) and $410) <> 0) or
        (DigestOf(Files[I].Path) <> Files[I].Digest) then
        RaiseException('程序文件校验不一致：' + Files[I].Path);
    end;
end;

procedure SavePlan(const Path: String);
var
  I, Count: Integer;
  Lines: TArrayOfString;
begin
  Count := 0;
  SetArrayLength(Lines, GetArrayLength(Files));
  for I := 0 to GetArrayLength(Files) - 1 do
    if Files[I].Kind = PayloadFile then
    begin
      Lines[Count] := Copy(Files[I].Path, Length(AddBackslash(StageDir)) + 1, MaxInt);
      Count := Count + 1;
    end;
  SetArrayLength(Lines, Count);
  if not SaveStringsToUTF8File(Path, Lines, False) then RaiseException('无法写入文件清单。');
end;

procedure RememberCli;
begin
  PriorCli := '';
  try
    CheckPathAncestors(ExtractFileDir(Cli));
    if CheckCliOwnership(True) then PriorCli := DigestOf(Cli)
    else PriorCli := 'missing';
  except
    Log('保留现有命令：' + GetExceptionMessage);
  end;
end;

procedure PublishCli;
var
  Marker, Params: String;
  Code: Integer;
begin
  if PriorCli = '' then Exit;
  Marker := ActiveDir + '\.jchtools-cli-pending';
  if FileOrDirExists(Marker) then
  begin
    if ((PayloadAttributes(Marker) and $410) <> 0) or
       (Pos(PriorCli + ':', ReadMarker(Marker)) <> 1) or not DeleteFile(Marker) then Exit;
  end;
  if not WriteMarker(Marker, PriorCli + ':' + Lowercase('{#CliDigest}')) then Exit;
#ifdef ReviewRemediationRoot
  if not ForceDirectories(ExtractFileDir(Cli)) then Exit;
  if (PriorCli = 'missing') and FileOrDirExists(Cli) then Exit;
  if (PriorCli <> 'missing') and (DigestOf(Cli) <> PriorCli) then Exit;
  if CopyFile(ActiveDir + '\jchocr.exe', Cli, False) and (DigestOf(Cli) = Lowercase('{#CliDigest}')) and
    RegWriteStringValue(HKCU, '{#InstallLocationKey}', CliOwnerValue, '{#CliDigest}') then DeleteFile(Marker);
#else
  Params := '--installer-cli';
  if not Exec(ActiveDir + '\' + DesktopExe, Params, ActiveDir, SW_HIDE, ewWaitUntilTerminated, Code) then
    Log('下次启动补齐命令，辅助程序未运行：' + SysErrorMessage(Code));
#endif
  if FileExists(Marker) then Log('命令尚未切换，下次启动重新核实归属。');
end;

procedure RegisterValue(const Key, Name, Data: String);
begin
  if not RegWriteStringValue(HKCU, Key, Name, Data) or not ValueMatches(Key, Name, Data) then
    Log('入口未写入正确目标：' + Key + ' / ' + Name);
end;

procedure PublishEntries;
var
  Mode, Path, Target: String;
begin
  Path := ActiveDir + '\update-installed';
  Target := ActiveDir + '\' + DesktopExe;
  if not FileOrDirExists(Path) and not SaveStringToFile(Path, '', False) then
    Log('未能写入安装标记：' + Path);
  RegisterValue('{#InstallLocationKey}', 'InstallDir', ActiveDir);
  RegisterValue('{#UninstallKey}', 'DisplayIcon', Target);
  UpdateShortcuts;
  try
    GuardActivationIdentity(False);
    RegisterValue('{#UpdateAppIdKey}', 'DisplayName', '秒启工具箱');
    RegisterValue('{#UpdateAppIdKey}', 'IconUri', Target);
  except
    Log('通知标识保持不变：' + GetExceptionMessage);
  end;
  try
    GuardActivationIdentity(True);
    RegisterValue('{#UpdateProtocolKey}', '', 'URL:秒启工具箱更新');
    RegisterValue('{#UpdateProtocolKey}', 'URL Protocol', '');
    RegisterValue('{#UpdateProtocolKey}\shell\open\command', '', ActivationCommand(ActiveDir));
  except
    Log('通知协议保持不变：' + GetExceptionMessage);
  end;
  if ExistingInstall then Mode := 'upgrade' else Mode := 'fresh';
  try
    ApplyAutostart(Mode);
  except
    Log('启动项保持不变：' + GetExceptionMessage);
  end;
  try
    PublishCli;
  except
    Log('命令入口保持不变：' + GetExceptionMessage);
  end;
end;
