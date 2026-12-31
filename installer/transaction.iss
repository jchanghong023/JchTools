const
  PayloadFile = 0;
  ExternalCli = 1;
  InstallMarker = 2;
  StampKey = '"build_stamp_utc"';
type
  TActivationKind = (ActivationProtocol, ActivationIcon);
  TActivationScope = (ActivationUpgrade, ActivationUninstall);
  TTrackedFile = record
    Path, Digest: String;
    Kind: Integer;
  end;
var
  Files: array of TTrackedFile;
  SelectedDesktop, SelectedQuickLaunch: Boolean;
  CliRemovalDigest, CliMatchedDigest, CliMatchedPending: String;
  UninstallLink, MainLink, DesktopLink, QuickLink: String;
  OldUninstallLink, OldMainLink, OldDesktopLink, OldQuickLink: String;
  ExpectedBytes: Int64;
  PriorCli, PriorCliRecord, PriorIcon: String;
  ShortcutPublicationFailed: Boolean;
  EntryRoot, EntryDir, EntryUninstaller, VerifiedMainLink: String;

function ReadEntryOrigin(const Directory: String; var Root, PriorDir, Uninstaller: String): Boolean;
var
  Data, Tail, ParsedRoot, ParsedDir, ParsedUninstaller, Reason: String;
  Split: Integer;
begin
  Result := False;
  Root := '';
  PriorDir := '';
  Uninstaller := '';
  if Directory = '' then Exit;
  CheckPathAncestors(Directory);
  Data := ReadMarker(Directory + '\.jchtools-entry-source');
  if Data = '' then Exit;
  Split := Pos('|', Data);
  if Split = 0 then RaiseException('原入口归属记录不可读：' + Directory);
  // 在局部 Unicode 字符串中完成解析与核验，最后一次性写回 var 参数。
  ParsedRoot := RequirePath(Copy(Data, 1, Split - 1));
  Tail := Copy(Data, Split + 1, Length(Data) - Split);
  Split := Pos('|', Tail);
  if Split = 0 then RaiseException('原入口归属记录不可读：' + Directory);
  ParsedDir := RequirePath(Copy(Tail, 1, Split - 1));
  Reason := '';
  if SameInstallPath(ParsedRoot, ExtractFileDrive(ParsedRoot) + '\') then Reason := '原根为驱动器根目录'
  else if SameInstallPath(ParsedDir, Directory) then Reason := '原目录指向当前目录'
  else if not SameInstallPath(ParsedRoot, ParsedDir) and not NumberedDirUnder(ParsedDir, ParsedRoot) then
    Reason := '原目录不是原根或其直接编号子目录';
  if Reason <> '' then
  begin
    Log(Format('拒绝原入口归属记录：%s；当前目录=%s，原根=%s，原目录=%s', [Reason, Directory, ParsedRoot, ParsedDir]));
    RaiseException('原入口归属记录与原安装根不匹配：' + Directory);
  end;
  CheckPathAncestors(ParsedDir);
  ParsedUninstaller := Copy(Tail, Split + 1, Length(Tail) - Split);
  if ParsedUninstaller <> '' then
  begin
    ParsedUninstaller := RequirePath(ParsedUninstaller);
    if not SameInstallPath(ExtractFileDir(ParsedUninstaller), ParsedRoot) or
      (Pos('unins', Lowercase(ExtractFileName(ParsedUninstaller))) <> 1) or
      not SameText(ExtractFileExt(ParsedUninstaller), '.exe') then
      RaiseException('原卸载入口归属记录无效：' + Directory);
  end;
  Root := ParsedRoot;
  PriorDir := ParsedDir;
  Uninstaller := ParsedUninstaller;
  Result := True;
end;

procedure PersistEntryOrigin;
var
  CacheRoot, CacheMarker: String;
begin
  if (PreviousDir = '') or SameInstallPath(PreviousDir, ActiveDir) then Exit;
  if not WriteMarker(ActiveDir + '\.jchtools-entry-source',
    PreviousRoot + '|' + PreviousDir + '|' + OldUninstaller) then
    RaiseException('无法记录原安装入口归属，未切换活动目录：' + ActiveDir);
  CacheMarker := PreviousDir + '\.jchtools-update-cache-root';
  CacheRoot := ReadMarker(CacheMarker);
  if CacheRoot = '' then
  begin
    if FileOrDirExists(CacheMarker) then RaiseException('无法读取原更新缓存归属：' + CacheMarker);
    if not SameInstallPath(PreviousRoot, InstallRoot) then CacheRoot := PreviousRoot;
  end;
  if CacheRoot <> '' then
  begin
    CacheRoot := RequirePath(CacheRoot);
    if SameInstallPath(CacheRoot, ExtractFileDrive(CacheRoot) + '\') or
      not WriteMarker(ActiveDir + '\.jchtools-update-cache-root', CacheRoot) then
      RaiseException('无法记录原更新缓存归属，未切换活动目录：' + ActiveDir);
  end;
end;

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
  FormerRoot: String;
begin
  Result := ShortcutHasTarget(Path, Target);
  if Result or (PreviousDir = '') then Exit;
  if not SameText(ExtractFileName(Target), DesktopExe) then
  begin
    if (PreviousRoot <> '') and (OldUninstaller <> '') then
      Result := ShortcutHasTarget(Path, OldUninstaller);
    if not Result and (EntryUninstaller <> '') then Result := ShortcutHasTarget(Path, EntryUninstaller);
    Exit;
  end;
  Result := ShortcutHasTarget(Path, PreviousDir + '\' + DesktopExe);
  FormerRoot := PreviousRoot;
  if FormerRoot = '' then FormerRoot := InstallRoot;
  if not Result and not SameInstallPath(FormerRoot, PreviousDir) then
    Result := ShortcutHasTarget(Path, FormerRoot + '\' + DesktopExe);
  if not Result and (EntryDir <> '') then Result := ShortcutHasTarget(Path, EntryDir + '\' + DesktopExe);
  if not Result and (EntryRoot <> '') then Result := ShortcutHasTarget(Path, EntryRoot + '\' + DesktopExe);
end;

// 用旧包构建时间和原卸载登记版本还原唯一文件名，不按通配符清理用户目录。
procedure RememberIcon;
var
  Path, Version, Stamp, Line: String;
  Lines: TArrayOfString;
  Size: Int64;
  I: Integer;
begin
  if PreviousDir = '' then Exit;
  try
    Version := ExistingValue('{#UninstallKey}', 'DisplayVersion');
    if Version = '' then Exit;
    for I := 1 to Length(Version) do
      if Pos(Version[I], '0123456789.') = 0 then Exit;
    Path := PreviousDir + '\BUILD-INFO.json';
    if ((PayloadAttributes(Path) and $410) <> 0) or not FileSize64(Path, Size) or
      (Size > 65536) or not LoadStringsFromFile(Path, Lines) then Exit;
    for I := 0 to GetArrayLength(Lines) - 1 do
    begin
      Line := Trim(Lines[I]);
      if Pos(StampKey, Line) = 1 then
      begin
        if Stamp <> '' then Exit;
        Line := Trim(Copy(Line, Length(StampKey) + 1, MaxInt));
        if Copy(Line, 1, 1) <> ':' then Exit;
        Line := Trim(Copy(Line, 2, MaxInt));
        Stamp := Copy(Line, 2, 15);
        if Line <> '"' + Stamp + '",' then Exit;
      end;
    end;
    if (Length(Stamp) <> 15) or (Copy(Stamp, 9, 1) <> '-') then Exit;
    for I := 1 to Length(Stamp) do
      if (I <> 9) and (Pos(Stamp[I], '0123456789') = 0) then Exit;
    if Copy(Version, Length(Version) - 1, 2) = '.0' then
      Delete(Version, Length(Version) - 1, 2);
    Path := PreviousDir + '\app-' + Version + '-' + Stamp + '.ico';
    if ((PayloadAttributes(Path) and $410) = 0) and
      SameText(DigestOf(Path), '{#GetSHA256OfFile("..\resources\app.ico")}') then
    begin
      PriorIcon := Path;
      Log('已核实旧包图标：' + Path);
    end;
  except
    Log('无法确认旧包图标归属，保留原文件：' + GetExceptionMessage);
  end;
end;

procedure RetirePriorIcon;
begin
  if (PriorIcon = '') or SameInstallPath(PriorIcon, ActiveDir + '\app-{#PackageSuffix}.ico') then Exit;
  try
    CheckPathAncestors(PreviousDir);
    if ShortcutPublicationFailed or ((PayloadAttributes(PriorIcon) and $410) <> 0) or
      not SameText(DigestOf(PriorIcon), '{#GetSHA256OfFile("..\resources\app.ico")}') then
      Log('快捷方式未完全迁移或图标归属已变化，保留：' + PriorIcon)
    else if DeleteFile(PriorIcon) then Log('已清理废弃的旧包图标：' + PriorIcon)
    else Log('旧包图标清理失败：' + PriorIcon + '：' + SysErrorMessage(DLLGetLastError));
  except
    Log('保留旧包图标：' + PriorIcon + '：' + GetExceptionMessage);
  end;
end;

procedure UpdateShortcut(const Path, Target, Icon: String);
var
  Created, Parameters, Pending: String;
begin
  if FileOrDirExists(Path) and not OwnsShortcut(Path, Target) then
    RaiseException('快捷方式已被其他程序占用：' + Path);
  if not ForceDirectories(ExtractFileDir(Path)) then RaiseException('无法创建快捷方式目录：' + Path);
  Parameters := '';
  if Path = UninstallLink then Parameters := '/LOG';
  CheckPathAncestors(ExtractFileDir(Path));
  if FileExists(Path) then
    Created := CreateShellLink(Path, '', Target, Parameters, ExtractFileDir(Target), Icon, 0, SW_SHOWNORMAL)
  else
  begin
    Pending := GenerateUniqueName(ExtractFileDir(Path), '.lnk');
    Created := CreateShellLink(Pending, '', Target, Parameters, ExtractFileDir(Target), Icon, 0, SW_SHOWNORMAL);
    if (Created = '') or not RenameFile(Pending, Path) then
    begin
      DeleteFile(Pending);
      RaiseException('无法就位快捷方式：' + Path);
    end;
  end;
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
    ShortcutPublicationFailed := True;
    Log('保留原快捷方式：' + Path + '：' + GetExceptionMessage);
  end;
end;

function StartLinkCandidate(Index: Integer): String;
begin
  Result := MainLink;
  if Index = 0 then Exit;
  if Index <= 32 then
    Result := ChangeFileExt(MainLink, '') + ' (' + IntToStr(Index + 1) + ').lnk'
  else
    Result := ExpandConstant('{userprograms}\秒启工具箱') + ' (' + IntToStr(Index - 32) + ').lnk';
end;

procedure PublishStartLink;
var
  Target, Icon, Candidate: String;
  I: Integer;
begin
#ifndef ReviewRemediationRoot
  Target := ActiveDir + '\' + DesktopExe;
  Icon := ActiveDir + '\app-{#PackageSuffix}.ico';
  VerifiedMainLink := '';
  for I := 0 to 64 do
  begin
    Candidate := StartLinkCandidate(I);
    try
      UpdateShortcut(Candidate, Target, Icon);
      VerifiedMainLink := Candidate;
      Break;
    except
      Log('开始菜单入口不可用：' + Candidate + '：' + GetExceptionMessage);
    end;
  end;
  if VerifiedMainLink = '' then RaiseException('没有可核实的新版开始菜单入口。');
#endif
end;

procedure UpdateShortcuts;
var
  Target, Icon, Uninstaller, Candidate: String;
  I: Integer;
begin
#ifndef ReviewRemediationRoot
  Target := ActiveDir + '\' + DesktopExe;
  Icon := ActiveDir + '\app-{#PackageSuffix}.ico';
  Uninstaller := ExpandConstant('{uninstallexe}');
  for I := 0 to 64 do
  begin
    Candidate := StartLinkCandidate(I);
    if Candidate <> VerifiedMainLink then PublishShortcut(Candidate, Target, '', False);
  end;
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

function ActivationMatches(const Target, Dir: String; Kind: TActivationKind): Boolean;
begin
  if Kind = ActivationProtocol then Result := SameText(Target, ActivationCommand(Dir))
  else Result := SameText(Target, Dir + '\' + DesktopExe);
end;

function OwnsActivation(const Target: String; Kind: TActivationKind; Scope: TActivationScope): Boolean;
begin
  Result := False;
  if Target = '' then Exit;
  Result := ActivationMatches(Target, ActiveDir, Kind);
  // 卸载只认活动目录和已核实的原入口记录，不采信升级时探测的旧位置。
  if not Result and (Scope = ActivationUpgrade) and (PreviousDir <> '') then
    Result := ActivationMatches(Target, PreviousDir, Kind) or ActivationMatches(Target, PreviousRoot, Kind);
  if not Result and (EntryDir <> '') then
    Result := ActivationMatches(Target, EntryDir, Kind) or ActivationMatches(Target, EntryRoot, Kind);
end;

procedure GuardActivationIdentity(Kind: TActivationKind);
var
  Target: String;
begin
  if Kind = ActivationProtocol then
  begin
    if RegistryKeyMissing('{#UpdateProtocolKey}') then Exit;
    Target := ExistingValue('{#UpdateProtocolKey}\shell\open\command', '');
  end
  else
  begin
    if RegistryKeyMissing('{#UpdateAppIdKey}') then Exit;
    Target := ExistingValue('{#UpdateAppIdKey}', 'IconUri');
  end;
  if OwnsActivation(Target, Kind, ActivationUpgrade) then Exit;
  if Kind = ActivationProtocol then
    RaiseException('更新通知协议已有其他归属，未接管现有入口。')
  else RaiseException('更新通知标识已有其他归属，未接管现有入口。');
end;

function LegacyCliOwnership: Boolean;
var
  LogFile, ControllerParams: String;
  Code: Integer;
begin
  Result := False;
  if PreviousDir = '' then Exit;
  LogFile := '-';
  if OldUninstaller <> '' then LogFile := ChangeFileExt(OldUninstaller, '.dat');
  ControllerParams := '--installer-legacy-cli ' + AddQuotes(LogFile) + ' ' +
    AddQuotes('{#AppIdentifier}') + ' ' + AddQuotes(Cli) + ' ' + AddQuotes(PreviousDir);
  if not Exec(BundledController, ControllerParams, ExpandConstant('{tmp}'), SW_HIDE,
    ewWaitUntilTerminated, Code) then RaiseException('无法核实旧版 OCR 命令归属：' + SysErrorMessage(Code));
  Log(Format('旧卸载清单核实：尝试=%s 文件=%s 命令=%s 结果=%d', [Attempt, LogFile, Cli, Code]));
  Result := Code = 0;
end;

function ValidCliDigest(const Value: String): Boolean;
var I: Integer;
begin
  Result := False;
  if Length(Value) <> 64 then Exit;
  for I := 1 to Length(Value) do
    if Pos(Value[I], '0123456789abcdef') = 0 then Exit;
  Result := True;
end;

function PendingCliOwnership(const Directory, Sha, Registered, Controller: String): Boolean;
var
  Code: Integer;
  Params: String;
begin
  Result := False;
  if (Directory = '') or not FileOrDirExists(Directory + '\.jchtools-cli-pending') then Exit;
  CheckPathAncestors(Directory);
  Params := '--installer-cli-owner ' + AddQuotes(Directory) + ' ' + AddQuotes(Sha) + ' ' + AddQuotes(Registered);
  if not Exec(Controller, Params, ExpandConstant('{tmp}'), SW_HIDE, ewWaitUntilTerminated, Code) then
    RaiseException('无法复核 OCR 命令待处理记录：' + SysErrorMessage(Code));
  Log(Format('OCR 命令待处理记录核实：目录=%s 结果=%d', [Directory, Code]));
  Result := Code = 0;
end;

function CheckCliOwnership: Boolean;
var
  RegisteredDigest, Sha, Controller: String;
begin
  Result := False;
  CliMatchedDigest := '';
  CliMatchedPending := '';
  if not ExistingInstall or not SameInstallPath(ExistingValue('{#InstallLocationKey}', 'InstallDir'), ActiveDir) then Exit;
  RegisteredDigest := Lowercase(ExistingValue('{#InstallLocationKey}', CliOwnerValue));
  if ((PayloadAttributes(Cli) and $410) <> 0) or not FileExists(Cli) then Exit;
  CheckPathAncestors(ExtractFileDir(Cli));
  Sha := DigestOf(Cli);
  Controller := ActiveDir + '\' + DesktopExe;
  // 辅助程序必须是本卸载器随包的前台，绝不执行修改过的目标。
  if FileOrDirExists(ActiveDir + '\.jchtools-cli-pending') and
    ((PayloadAttributes(Controller) and $410) = 0) and
    SameText(DigestOf(Controller), '{#GetSHA256OfFile(SourceDir + "\JchTools.exe")}') and
    PendingCliOwnership(ActiveDir, Sha, RegisteredDigest, Controller) then
    CliMatchedPending := ReadMarker(ActiveDir + '\.jchtools-cli-pending');
  Result := ValidCliDigest(Sha) and ((Sha = RegisteredDigest) or (CliMatchedPending <> ''));
  if Result then CliMatchedDigest := Sha;
end;

procedure ApplyAutostart(const Mode: String);
var
  Params, SourceDir, SourceRoot: String;
  Code: Integer;
begin
  SourceDir := PreviousDir;
  SourceRoot := PreviousRoot;
  if (Mode = 'check-uninstall') or (Mode = 'uninstall') then
  begin
    // 活动宿主由实际映像核实；迁移失败的旧命令仍按切换前保存的根和目录核对。
    SourceRoot := InstallRoot;
    if EntryDir <> '' then
    begin
      SourceRoot := EntryRoot;
      SourceDir := EntryDir;
    end;
  end;
  if SourceDir = '' then SourceDir := '-';
  if SourceRoot = '' then SourceRoot := '-';
  Params := '--maintenance-autostart ' + Mode + ' ' + AddQuotes(InstallRoot) + ' ' +
    AddQuotes(SourceDir) + ' ' + Attempt;
  if Mode <> 'fresh' then Params := Params + ' ' + AddQuotes(SourceRoot);
#ifdef ReviewRemediationRoot
  Params := Params + ' ' + AddQuotes('{#SnapRunKey}') + ' ' + AddQuotes('{#SnapApprovalKey}');
#endif
  if not Exec(ActiveDir + '\' + BackgroundHost, Params, ActiveDir, SW_HIDE, ewWaitUntilTerminated, Code) then
    RaiseException('无法核实后台登录启动项：' + SysErrorMessage(Code));
  Log(Format('后台登录启动核对：尝试=%s 模式=%s 结果=%d', [Attempt, Mode, Code]));
  if (Code = 3) and (Mode = 'upgrade') and (EntryDir <> '') and not SameInstallPath(EntryDir, PreviousDir) then
  begin
    Params := '--maintenance-autostart upgrade ' + AddQuotes(InstallRoot) + ' ' +
      AddQuotes(EntryDir) + ' ' + Attempt + ' ' + AddQuotes(EntryRoot);
#ifdef ReviewRemediationRoot
    Params := Params + ' ' + AddQuotes('{#SnapRunKey}') + ' ' + AddQuotes('{#SnapApprovalKey}');
#endif
    if not Exec(ActiveDir + '\' + BackgroundHost, Params, ActiveDir, SW_HIDE, ewWaitUntilTerminated, Code) then
      RaiseException('无法复核先前登录入口：' + SysErrorMessage(Code));
    Log(Format('先前登录入口复核：目录=%s 结果=%d', [EntryDir, Code]));
  end;
  if Code = 3 then
  begin
    if (Mode = 'uninstall') or (Mode = 'check-uninstall') then
    begin
      Log('保留不属于本安装的后台登录启动项。');
      Exit;
    end;
    RaiseException('后台登录启动项已有其他归属，未覆盖；请先处理冲突再重试。');
  end;
  if Code <> 0 then RaiseException(Format('后台登录启动项未获确认：{#SnapRunKey} / ' + ApRunValue +
    '（退出码 %d）。', [Code]));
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

procedure RememberMissingCliRecord;
var
  Marker, Packaged, Data, Prior, Sha: String;
  Split: Integer;
begin
  if PreviousDir = '' then Exit;
  Marker := PreviousDir + '\.jchtools-cli-pending';
  if not FileOrDirExists(Marker) then Exit;
  Packaged := PreviousDir + '\jchocr.exe';
  CheckPathAncestors(PreviousDir);
  Data := ReadMarker(Marker);
  Split := Pos(':', Data);
  if (Split = 0) or not ExactCliRecord(Marker, Data) or
    ((PayloadAttributes(Packaged) and $410) <> 0) then Exit;
  Prior := Copy(Data, 1, Split - 1);
  Sha := Copy(Data, Split + 1, MaxInt);
  if (Prior <> 'missing') and not ValidCliDigest(Prior) and
    not ((Pos('registered-', Prior) = 1) and ValidCliDigest(Copy(Prior, 12, MaxInt))) then Exit;
  if not ValidCliDigest(Sha) or (Sha <> DigestOf(Packaged)) then Exit;
  // 只授权替换旧记录，绝不据此覆盖后来出现的外部命令。
  PriorCliRecord := Data;
  Log('外部命令缺失，已按旧包核实可迁移的补齐记录：' + Marker);
end;

procedure RememberCli;
var
  Sha, Registered: String;
begin
  PriorCli := '';
  PriorCliRecord := '';
  try
    CheckPathAncestors(ExtractFileDir(Cli));
    if PayloadAttributes(Cli) = $FFFFFFFF then
    begin
      if not FileOrDirExists(Cli) then
      begin
        PriorCli := 'missing';
        RememberMissingCliRecord;
      end;
      Exit;
    end;
    if (PayloadAttributes(Cli) and $410) <> 0 then RaiseException('WindowsApps 命令不是普通文件：' + Cli);
    if not ExistingInstall or (PreviousDir = '') then RaiseException('无法核实现有 OCR 命令所属的原安装。');
    Registered := Lowercase(ExistingValue('{#InstallLocationKey}', CliOwnerValue));
    try
      Sha := DigestOf(Cli);
    except
      if not ValidCliDigest(Registered) then RaiseException(GetExceptionMessage);
      PriorCli := 'registered-' + Registered;
      Log('OCR 命令暂不可读，下次补齐前要重新核实登记和文件：' + Cli + '：' + GetExceptionMessage);
      Sha := Registered;
    end;
    if FileOrDirExists(PreviousDir + '\.jchtools-cli-pending') and
      PendingCliOwnership(PreviousDir, Sha, Registered, BundledController) then
      PriorCliRecord := ReadMarker(PreviousDir + '\.jchtools-cli-pending');
    if PriorCli <> '' then Exit;
    if ValidCliDigest(Sha) and ((Sha = Registered) or (PriorCliRecord <> '') or
      ((Registered = '') and LegacyCliOwnership)) then PriorCli := Sha
    else RaiseException('WindowsApps 的 jchocr.exe 不是本安装的已知命令。');
  except
    Log('保留现有命令，未安排补齐：' + GetExceptionMessage);
  end;
end;

procedure KeepCliOwnershipBeforeDeploy;
begin
  if not ValidCliDigest(PriorCli) then Exit;
  if SameText(ExistingValue('{#InstallLocationKey}', CliOwnerValue), PriorCli) then Exit;
  if RegWriteStringValue(HKCU, '{#InstallLocationKey}', CliOwnerValue, PriorCli) and
    ValueMatches('{#InstallLocationKey}', CliOwnerValue, PriorCli) then
    Log('已持久记录核实过的旧 OCR 命令摘要。')
  else
  begin
    IsolatedInstall := True;
    Log('旧命令摘要无法登记，保留其原有包内归属证据。');
  end;
end;

procedure PublishCli;
var
  Marker, Params, Expected, Actual: String;
  Code: Integer;
begin
  if PriorCli = '' then Exit;
  Marker := ActiveDir + '\.jchtools-cli-pending';
  Expected := '';
  if SameInstallPath(ActiveDir, PreviousDir) then Expected := PriorCliRecord;
  Actual := PriorCli + ':' + Lowercase('{#CliDigest}');
  if not StoreMarker(Marker, Actual, Expected) then
  begin
    if FileOrDirExists(Marker) and ((Expected = '') or (ReadMarker(Marker) <> Expected)) then
      Log('OCR 补齐记录冲突，保留原内容：' + Marker)
    else Log('OCR 补齐记录写入或原子替换失败：' + Marker + '：' + SysErrorMessage(DLLGetLastError));
    Log('本轮未确认新版命令补齐安排；不会依据未写成的新记录重试。');
    Exit;
  end;
#ifdef ReviewRemediationRoot
  if not ForceDirectories(ExtractFileDir(Cli)) then Exit;
  if (PriorCli = 'missing') and FileOrDirExists(Cli) then Exit;
  if (PriorCli <> 'missing') and (DigestOf(Cli) <> PriorCli) then Exit;
  if CopyFile(ActiveDir + '\jchocr.exe', Cli, False) and (DigestOf(Cli) = Lowercase('{#CliDigest}')) and
    RegWriteStringValue(HKCU, '{#InstallLocationKey}', CliOwnerValue, '{#CliDigest}') then DeleteFile(Marker);
#else
  Params := '--installer-cli';
  if not Exec(ActiveDir + '\' + DesktopExe, Params, ActiveDir, SW_HIDE, ewWaitUntilTerminated, Code) then
    Log('下次启动补齐命令，辅助程序未运行：' + SysErrorMessage(Code))
  else Log(Format('本轮命令补齐辅助程序退出：结果=%d', [Code]));
#endif
  if FileExists(Marker) then Log('命令尚未切换，下次启动重新核实归属。');
end;

procedure RegisterValue(const Key, Name, Data: String);
begin
  if not RegWriteStringValue(HKCU, Key, Name, Data) or not ValueMatches(Key, Name, Data) then
    Log('入口未写入正确目标：' + Key + ' / ' + Name);
end;

procedure PublishRequiredEntries(const FactsDir: String);
var
  Path, Target: String;
begin
  Path := ActiveDir + '\update-installed';
  Target := ActiveDir + '\' + DesktopExe;
  if not FileOrDirExists(Path) and not SaveStringToFile(Path, '', False) then
    Log('未能写入安装标记：' + Path);
  PersistEntryOrigin;
  PublishStartLink;
  if not FileExists(Target) then RaiseException('未能核实新版主程序：' + Target);
#ifndef ReviewRemediationRoot
  if not WriteMarker(FactsDir + 'verified-start-link', VerifiedMainLink) then
    RaiseException('无法记录已核实的新版启动入口：' + VerifiedMainLink);
#endif
  RegisterValue('{#InstallLocationKey}', 'InstallDir', ActiveDir);
  if not ValueMatches('{#InstallLocationKey}', 'InstallDir', ActiveDir) then
    RaiseException('新版实际目录未获登记确认：' + ActiveDir);
end;

procedure PublishEntries;
var
  Mode, Target: String;
begin
  Target := ActiveDir + '\' + DesktopExe;
  UpdateShortcuts;
  RegisterValue('{#UninstallKey}', 'DisplayIcon', Target);
  try
    GuardActivationIdentity(ActivationIcon);
    RegisterValue('{#UpdateAppIdKey}', 'DisplayName', '秒启工具箱');
    RegisterValue('{#UpdateAppIdKey}', 'IconUri', Target);
  except
    Log('通知标识保持不变：' + GetExceptionMessage);
  end;
  try
    GuardActivationIdentity(ActivationProtocol);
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
