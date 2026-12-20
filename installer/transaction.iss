const
  PayloadFile = 0;
  ExternalCli = 1;
  RetiredFile = 2;
  ShortcutFile = 3;
  UninstallerFile = 4;
  InstallMarker = 5;
type
  TTrackedFile = record
    Path, Digest, Original: String;
    Kind: Integer;
  end;
  TTrackedValue = record
    Key, Name, Expected, Original: String;
    Present, CompareOnly: Boolean;
  end;
var
  Files: array of TTrackedFile;
  Values: array of TTrackedValue;
  Journal: String;
  SnapshotStaged, SnapshotActive, InstallCommitted, CliOwned: Boolean;
  SelectedDesktop, SelectedQuickLaunch: Boolean;
  UninstallLink, MainLink, DesktopLink, QuickLink: String;
  OldUninstallLink, OldMainLink, OldDesktopLink, OldQuickLink: String;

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
  #if EntryName != "." && EntryName != ".." && EntryName != PayloadExclude
    #if DirExists(AddBackslash(SourceDir) + RelativeName)
      #define private ParentPrefix PayloadPrefix
      #define private ParentHandle PayloadHandle
      #expr PayloadPrefix = RelativeName + "\"
      #call EmitPayloadFiles
      #expr PayloadHandle = ParentHandle
      #expr PayloadPrefix = ParentPrefix
    #else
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

procedure BuildFilePlan(Uninstalling: Boolean);
var
  Root, Base, Group, OldGroup, Desktop, QuickLaunch: String;
begin
  SetArrayLength(Files, 0);
  Root := AddBackslash(ActiveDir);
  #call EmitPayloadFiles
  AddFile(Root + 'app-{#PackageSuffix}.ico', '{#GetSHA256OfFile("..\resources\app.ico")}', PayloadFile);
  AddFile(Root + 'close-installed-processes.ps1', '{#GetSHA256OfFile("close-installed-processes.ps1")}', PayloadFile);
  AddFile(Cli, '{#CliDigest}', ExternalCli);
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
  AddFile(MainLink, '', ShortcutFile);
  AddFile(UninstallLink, '', ShortcutFile);
  AddFile(DesktopLink, '', ShortcutFile);
  AddFile(QuickLink, '', ShortcutFile);
  AddFile(OldMainLink, '', ShortcutFile);
  AddFile(OldUninstallLink, '', ShortcutFile);
  AddFile(OldDesktopLink, '', ShortcutFile);
  AddFile(OldQuickLink, '', ShortcutFile);
#endif
  if Uninstalling then Exit;
  AddFile(Root + LegacyHost, '', RetiredFile);
  AddFile(Root + 'jchocr.exe', '', RetiredFile);
  // 旧编号目录是实际运行目录；同 AppId 原根目录留下的旧入口也仅在提交前一并撤除。
  if not SameInstallPath(InstallRoot, ActiveDir) then
  begin
    AddFile(InstallRoot + '\' + LegacyHost, '', RetiredFile);
    // 根目录中未登记的新宿主不属于本轮迁移。
    AddFile(InstallRoot + '\' + DesktopExe, '', RetiredFile);
    AddFile(InstallRoot + '\jchocr.exe', '', RetiredFile);
  end;
  Base := OldUninstaller;
  if Base = '' then Base := InstallRoot + '\unins000.exe';
  AddFile(Base, '', UninstallerFile);
  AddFile(ChangeFileExt(Base, '.dat'), '', UninstallerFile);
  AddFile(ChangeFileExt(Base, '.msg'), '', UninstallerFile);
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
begin
  Result := ShortcutHasTarget(Path, Target);
  if not Result and not SameInstallPath(InstallRoot, ActiveDir) and (ExtractFileName(Target) = DesktopExe) then
    Result := ShortcutHasTarget(Path, InstallRoot + '\' + DesktopExe);
end;

procedure UpdateShortcut(const Path, Target, Icon: String);
var
  Created, Parameters: String;
begin
  if FileExists(Path) and not OwnsShortcut(Path, Target) and
    not ((OldUninstaller <> '') and OwnsShortcut(Path, OldUninstaller)) then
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

procedure UpdateShortcuts;
var
  Target, Icon, Uninstaller: String;
begin
#ifndef ReviewRemediationRoot
  Target := ActiveDir + '\' + DesktopExe;
  Icon := ActiveDir + '\app-{#PackageSuffix}.ico';
  Uninstaller := ExpandConstant('{uninstallexe}');
  UpdateShortcut(MainLink, Target, Icon);
  UpdateShortcut(UninstallLink, Uninstaller, '');
  if SelectedDesktop then UpdateShortcut(DesktopLink, Target, Icon)
  else RetireShortcut(DesktopLink, Target);
  if SelectedQuickLaunch then UpdateShortcut(QuickLink, Target, Icon)
  else RetireShortcut(QuickLink, Target);
  RetireShortcut(OldMainLink, Target);
  RetireShortcut(OldUninstallLink, Uninstaller);
  RetireShortcut(OldDesktopLink, Target);
  RetireShortcut(OldQuickLink, Target);
#endif
end;

function RunCommand(const Dir, Exe: String): String;
begin
  Result := '"' + Dir + '\' + Exe + '" --service--autostart';
end;

function ActivationCommand(const Dir: String): String;
begin
  Result := '"' + Dir + '\' + DesktopExe + '" --update-activation "%1"';
end;

procedure AddValue(const Key, Name, Expected: String; CompareOnly: Boolean);
var
  N: Integer;
begin
  N := GetArrayLength(Values);
  SetArrayLength(Values, N + 1);
  Values[N].Key := Key;
  Values[N].Name := Name;
  Values[N].Expected := Expected;
  Values[N].CompareOnly := CompareOnly;
end;

procedure BuildValuePlan;
var
  Protocol: String;
begin
  SetArrayLength(Values, 0);
  Protocol := '{#UpdateProtocolKey}\shell\open\command';
  AddValue('{#UpdateAppIdKey}', 'DisplayName', '秒启工具箱', False);
  AddValue('{#UpdateAppIdKey}', 'IconUri', ActiveDir + '\' + DesktopExe, False);
  AddValue('{#UpdateProtocolKey}', '', 'URL:秒启工具箱更新', False);
  AddValue('{#UpdateProtocolKey}', 'URL Protocol', '', False);
  AddValue(Protocol, '', ActivationCommand(ActiveDir), False);
  AddValue('{#SnapRunKey}', ApRunValue, RunCommand(ActiveDir, BackgroundHost), True);
  AddValue('{#InstallLocationKey}', CliOwnerValue, '{#CliDigest}', False);
  // 唯一的实际目录指向最后发布；恢复时则最后恢复各入口原值。
  AddValue('{#InstallLocationKey}', 'InstallDir', ActiveDir, False);
end;

procedure GuardActivationIdentity;
var
  Command, Icon: String;
begin
  Command := ExistingValue('{#UpdateProtocolKey}\shell\open\command', '');
  Icon := ExistingValue('{#UpdateAppIdKey}', 'IconUri');
  if (not RegistryKeyMissing('{#UpdateProtocolKey}')) and
    not (SameText(Command, ActivationCommand(ActiveDir)) or
      (ExistingInstall and SameText(Command, ActivationCommand(InstallRoot)))) then
    RaiseException('更新通知协议已有其他归属，未接管现有入口。');
  if (not RegistryKeyMissing('{#UpdateAppIdKey}')) and
    not (SameText(Icon, ActiveDir + '\' + DesktopExe) or
      (ExistingInstall and SameText(Icon, InstallRoot + '\' + DesktopExe))) then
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
  Sha, RegisteredDigest: String;
begin
  Result := False;
  ReuseCli := False;
  if not FileExists(Cli) then
  begin
    if FileOrDirExists(Cli) or (PayloadAttributes(Cli) <> $FFFFFFFF) then
      RaiseException('WindowsApps 中存在无法确认归属的 OCR 命令。');
    Exit;
  end;
  if (PayloadAttributes(Cli) and $410) = 0 then
  begin
    Sha := DigestOf(Cli);
    RegisteredDigest := Lowercase(ExistingValue('{#InstallLocationKey}', CliOwnerValue));
    Result := ExistingInstall and (Sha <> '') and (Sha = RegisteredDigest) and
      (Installing or (Sha = Lowercase('{#CliDigest}')));
    if Installing then
    begin
      // 没有摘要的旧版只认可其 AppId 的旧卸载清单确认由原安装创建的固定入口。
      // 不运行未知命令，不覆盖别名、未经登记的副本或已与摘要失配的命令。
      if ExistingInstall and (RegisteredDigest = '') then Result := LegacyCliOwnership;
      ReuseCli := Result and (Sha = Lowercase('{#CliDigest}'));
    end;
  end;
  if Installing and not Result then RaiseException('WindowsApps 的 jchocr.exe 不是本安装的已知命令，未覆盖。');
end;

procedure ApplyAutostart(const Mode: String);
var
  Params: String;
  Code: Integer;
begin
  Params := '--maintenance-autostart ' + Mode + ' ' + AddQuotes(InstallRoot) + ' ' +
    AddQuotes(ActiveDir) + ' ' + Attempt;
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

function HasLineBreak(const Text: String): Boolean;
begin
  Result := (Pos(#13, Text) > 0) or (Pos(#10, Text) > 0);
end;

procedure SnapshotUninstallKey;
var
  Names, Children, Lines: TArrayOfString;
  I, N: Integer;
  Number: Cardinal;
  Key, Text: String;
begin
  Key := '{#UninstallKey}';
  SetArrayLength(Lines, 1);
  Lines[0] := 'missing';
  if not RegistryKeyMissing(Key) then
  begin
    if not RegGetSubkeyNames(HKCU, Key, Children) or (GetArrayLength(Children) <> 0) or
      not RegGetValueNames(HKCU, Key, Names) then RaiseException('无法核实原卸载登记的内容。');
    Lines[0] := 'present';
    SetArrayLength(Lines, 1 + 3 * GetArrayLength(Names));
    for I := 0 to GetArrayLength(Names) - 1 do
    begin
      N := 1 + 3 * I;
      Lines[N] := Names[I];
      if RegQueryDWordValue(HKCU, Key, Names[I], Number) then
      begin
        Lines[N + 1] := 'dword';
        Lines[N + 2] := IntToStr(Number);
      end
      else if RegQueryStringValue(HKCU, Key, Names[I], Text) and not HasLineBreak(Text) then
      begin
        Lines[N + 1] := 'string';
        Lines[N + 2] := Text;
      end
      else
        RaiseException('无法保存原卸载登记的类型或内容：' + Names[I]);
      if HasLineBreak(Names[I]) then RaiseException('卸载登记的名称中存在异常换行。');
    end;
  end;
  if not SaveStringsToUTF8File(Journal + '\uninstall-key', Lines, False) then
    RaiseException('无法保存原卸载登记。');
end;

function RestoreUninstallKey: Boolean;
var
  Lines, Names, Children: TArrayOfString;
  Index, N, Count: Integer;
  Key, Location, Name, Stored: String;
  Expected: Int64;
  VerifyNumber: Cardinal;
begin
  Key := '{#UninstallKey}';
  Result := False;
  if (PayloadAttributes(Journal + '\uninstall-key') and $410) <> 0 then Exit;
  if not LoadStringsFromFile(Journal + '\uninstall-key', Lines) then Exit;
  Count := GetArrayLength(Lines);
  if (Count = 0) or (((Count - 1) mod 3) <> 0) then Exit;
  Location := ExistingValue(Key, 'InstallLocation');
  if (Location <> '') and not SameInstallPath(RequirePath(Location), InstallRoot) then Exit;
  if RegistryKeyMissing(Key) then SetArrayLength(Names, 0)
  else if not RegGetSubkeyNames(HKCU, Key, Children) or (GetArrayLength(Children) <> 0) or
    not RegGetValueNames(HKCU, Key, Names) then Exit;
  if Lines[0] = 'missing' then
  begin
    if Count <> 1 then Exit;
    // 过去没有该项；仅在本轮的原生登记能确认属于同一安装根时撤回它。
    if RegistryKeyMissing(Key) then Result := True
    else if Location <> '' then Result := RegDeleteKeyIncludingSubkeys(HKCU, Key);
    Exit;
  end;
  if Lines[0] <> 'present' then Exit;
  for N := 0 to GetArrayLength(Names) - 1 do
  begin
    Index := 1;
    while (Index < Count) and not SameText(Names[N], Lines[Index]) do Index := Index + 3;
    if (Index = Count) and not RegDeleteValue(HKCU, Key, Names[N]) then Exit;
  end;
  Index := 1;
  while Index < Count do
  begin
    Name := Lines[Index];
    Stored := Lines[Index + 2];
    if Lines[Index + 1] = 'dword' then
    begin
      Expected := StrToInt64Def(Stored, -1);
      if (Expected < 0) or (Expected > $FFFFFFFF) or
        not RegWriteDWordValue(HKCU, Key, Name, Expected) or
        not RegQueryDWordValue(HKCU, Key, Name, VerifyNumber) or (VerifyNumber <> Expected) then Exit;
    end
    else if Lines[Index + 1] = 'string' then
    begin
      if not RegWriteStringValue(HKCU, Key, Name, Stored) or not ValueMatches(Key, Name, Stored) then Exit;
    end
    else Exit;
    Index := Index + 3;
  end;
  Result := True;
end;

function BackupPath(I: Integer): String;
begin
  Result := Journal + '\file-' + IntToStr(I);
end;

procedure CleanJournal;
var
  I: Integer;
begin
  if FileExists(Journal + '\unfinished') and not DeleteFile(Journal + '\unfinished') then
  begin
    Log('无法撤销启动屏障，保留完整回退材料：' + Journal);
    Exit;
  end;
  for I := 0 to GetArrayLength(Files) - 1 do DeleteFile(BackupPath(I));
  DeleteFile(Journal + '\uninstall-key');
  DeleteFile(Journal + '\inventory');
  DeleteFile(Journal + '\rolled-back');
  DeleteFile(Journal + '\committed');
  DeleteFile(Journal + '\staging');
  if not RemoveDir(Journal) then Log('维护备份目录未能清空，保留未确认归属的内容：' + Journal);
  SnapshotStaged := False;
end;

procedure CreateJournal;
var
  I, N, Offset: Integer;
  Lines: TArrayOfString;
  Path, Original: String;
  Present: Boolean;
begin
  if FileOrDirExists(Journal) or not ForceDirectories(Journal) then
    RaiseException('无法为本轮建立独占的回退目录：' + Journal);
  if not WriteMarker(Journal + '\staging', '{#PackageSuffix}') then
  begin
    RemoveDir(Journal);
    RaiseException('无法建立本轮回退记录：' + Journal);
  end;
  SnapshotStaged := True;
  SetArrayLength(Lines, 2 + 2 * GetArrayLength(Files) + 4 * GetArrayLength(Values));
  Lines[0] := ActiveDir;
  Lines[1] := OldUninstaller;
  N := 2;
  for I := 0 to GetArrayLength(Files) - 1 do
  begin
    Path := Files[I].Path;
    Files[I].Original := DigestOf(Path);
    if Files[I].Original <> '' then
    begin
      if not CopyFile(Path, BackupPath(I), True) or (DigestOf(BackupPath(I)) <> Files[I].Original) then
        RaiseException('无法保存或复核原文件：' + Path);
    end;
    Lines[N] := Path;
    Lines[N + 1] := Files[I].Original;
    N := N + 2;
  end;
  for I := 0 to GetArrayLength(Values) - 1 do
  begin
    if not ReadStringValue(Values[I].Key, Values[I].Name, Present, Original) then
      RaiseException('无法保存原有入口：' + Values[I].Key + ' / ' + Values[I].Name);
    Values[I].Present := Present;
    Values[I].Original := Original;
    if (Pos(#13, Original) > 0) or (Pos(#10, Original) > 0) then
      RaiseException('入口有异常换行，未执行迁移：' + Values[I].Key);
    Offset := 0;
    if Values[I].Present then Offset := 1;
    Lines[N] := Values[I].Key;
    Lines[N + 1] := Values[I].Name;
    Lines[N + 2] := IntToStr(Offset);
    Lines[N + 3] := Values[I].Original;
    N := N + 4;
  end;
  SnapshotUninstallKey;
  if not SaveStringsToUTF8File(Journal + '\inventory', Lines, False) or
    not WriteMarker(Journal + '\unfinished', '{#PackageSuffix}') then
    RaiseException('无法提交原程序与入口的回退记录。');
  SnapshotActive := True;
  Log(Format('已核实回退材料：尝试=%s 文件=%d 登记=%d', [Attempt, GetArrayLength(Files), GetArrayLength(Values)]));
end;

function RestoreValue(I: Integer): Boolean;
var
  Current: String;
  Present: Boolean;
begin
  Result := False;
  if not ReadStringValue(Values[I].Key, Values[I].Name, Present, Current) then Exit;
  if (Present = Values[I].Present) and (Current = Values[I].Original) then
  begin
    Result := True;
    Exit;
  end;
  // 若第三方在事务期间写入其他值，不把它当成我们的写入来回滚。
  if not Present or (Current <> Values[I].Expected) then Exit;
  if Values[I].Present then
    Result := RegWriteStringValue(HKCU, Values[I].Key, Values[I].Name, Values[I].Original) and
      ValueMatches(Values[I].Key, Values[I].Name, Values[I].Original)
  else
    Result := RegDeleteValue(HKCU, Values[I].Key, Values[I].Name) and
      not RegValueExists(HKCU, Values[I].Key, Values[I].Name);
end;

function RestoreFile(I: Integer): Boolean;
var
  Path, Current: String;
begin
  Path := Files[I].Path;
  Current := DigestOf(Path);
  Result := True;
  if Current = Files[I].Original then Exit;
  CheckWritableFile(Path);
  if (Current <> '') and ((Files[I].Kind = PayloadFile) or (Files[I].Kind = ExternalCli) or
    (Files[I].Kind = InstallMarker)) and (Current <> Files[I].Digest) then
  begin
    Result := False;
    Exit;
  end;
  if Files[I].Original = '' then
  begin
    // 不能把当轮从未写入的同名外部文件当成本产品。
    if ((Files[I].Kind = PayloadFile) or (Files[I].Kind = ExternalCli)) and
      (Current <> Files[I].Digest) then Result := False
    else if Files[I].Kind = RetiredFile then Result := False
    else Result := DeleteFile(Path);
  end
  else
  begin
    if DigestOf(BackupPath(I)) <> Files[I].Original then
    begin
      Result := False;
      Exit;
    end;
    Result := CopyFile(BackupPath(I), Path, False) and (DigestOf(Path) = Files[I].Original);
  end;
end;

function RestoreJournal: Boolean;
var
  I: Integer;
begin
  Result := True;
  for I := 0 to GetArrayLength(Files) - 1 do
    try
      if not RestoreFile(I) then
      begin
        Result := False;
        Log('无法回退文件：' + Files[I].Path);
      end;
    except
      Result := False;
      Log('回退文件失败：' + Files[I].Path + '：' + GetExceptionMessage);
    end;
  for I := 0 to GetArrayLength(Values) - 1 do
    if not RestoreValue(I) then
    begin
      Result := False;
      Log('无法回退登记：' + Values[I].Key + ' / ' + Values[I].Name);
    end;
  if not RestoreUninstallKey then
  begin
    Result := False;
    Log('无法复原或核实原卸载登记。');
  end;
  if Result then
    Result := WriteMarker(Journal + '\rolled-back', '{#PackageSuffix}');
  if Result then
  begin
    Log('已回退并核实本轮程序与入口：' + Attempt);
    CleanJournal;
    Result := not FileExists(Journal + '\unfinished');
    SnapshotActive := False;
  end;
  if not Result then Log('回退未完成；保留维护材料：' + Journal);
end;

procedure RecoverJournal;
var
  Lines: TArrayOfString;
  I, N, Decision: Integer;
begin
  if not FileOrDirExists(Journal) then Exit;
  CheckPathAncestors(Journal);
  if not Exec(BundledController, '--installer-transaction ' + AddQuotes(Journal) + ' ' + AddQuotes('{#PackageSuffix}'),
    ExpandConstant('{tmp}'), SW_HIDE, ewWaitUntilTerminated, Decision) then
    RaiseException('无法确认回退阶段：' + SysErrorMessage(Decision));
  Log(Format('检查之前的安装尝试：尝试=%s 阶段=%d 路径=%s', [Attempt, Decision, Journal]));
  if Decision = 0 then Exit;
  if Decision = 10 then
  begin
    CleanJournal;
    Exit;
  end;
  if Decision <> 11 then
    RaiseException('无法核实原回退记录。请用同一安装包恢复并查看日志：' + Journal);
  if not LoadStringsFromFile(Journal + '\inventory', Lines) or
    (GetArrayLength(Lines) <> 2 + 2 * GetArrayLength(Files) + 4 * GetArrayLength(Values)) or
    not SameInstallPath(Lines[0], ActiveDir) then RaiseException('回退清单与本安装不一致，未改写文件。');
  N := 2;
  for I := 0 to GetArrayLength(Files) - 1 do
  begin
    if not SameInstallPath(Lines[N], Files[I].Path) then
      RaiseException('回退文件与本轮载荷不匹配，未恢复：' + Files[I].Path);
    Files[I].Original := Lines[N + 1];
    if (Files[I].Original <> '') and (DigestOf(BackupPath(I)) <> Files[I].Original) then
      RaiseException('回退文件校验失败：' + Files[I].Path);
    N := N + 2;
  end;
  for I := 0 to GetArrayLength(Values) - 1 do
  begin
    if (Lines[N] <> Values[I].Key) or (Lines[N + 1] <> Values[I].Name) then
      RaiseException('回退登记与本轮安装不匹配：' + Values[I].Key);
    Values[I].Present := Lines[N + 2] = '1';
    Values[I].Original := Lines[N + 3];
    N := N + 4;
  end;
  if not RestoreJournal then RaiseException('上一次安装尚未恢复完整。请保留维护材料，查看日志处理未恢复项。');
end;

procedure VerifyPackage;
var
  I: Integer;
begin
  for I := 0 to GetArrayLength(Files) - 1 do
    if (Files[I].Kind = PayloadFile) or (Files[I].Kind = ExternalCli) then
      if DigestOf(Files[I].Path) <> Files[I].Digest then
        RaiseException('文件未成功替换或校验不一致：' + Files[I].Path);
end;

procedure PublishEntries;
var
  I: Integer;
  Mode, Path, Current: String;
  Present: Boolean;
begin
  VerifyPackage;
  RequireLiveLease;
  for I := 0 to GetArrayLength(Values) - 1 do
    if not ReadStringValue(Values[I].Key, Values[I].Name, Present, Current) or
      (Present <> Values[I].Present) or (Current <> Values[I].Original) then
      RaiseException('安装过程中入口已变更，未覆盖：' + Values[I].Key + ' / ' + Values[I].Name);
  UpdateShortcuts;
  Path := ActiveDir + '\update-installed';
  if not FileExists(Path) and not SaveStringToFile(Path, '', False) then
    RaiseException('无法登记安装时间。');
  for I := 0 to GetArrayLength(Files) - 1 do
  begin
    Path := Files[I].Path;
    if (Files[I].Kind = RetiredFile) and FileExists(Path) then
      if not DeleteFile(Path) then RaiseException('旧程序未释放或无法撤下：' + Path);
  end;
  if ExistingInstall then Mode := 'upgrade' else Mode := 'fresh';
  ApplyAutostart(Mode);
  for I := 0 to GetArrayLength(Values) - 1 do
    if not Values[I].CompareOnly then
    begin
      if not RegWriteStringValue(HKCU, Values[I].Key, Values[I].Name, Values[I].Expected) or
        not ValueMatches(Values[I].Key, Values[I].Name, Values[I].Expected) then
        RaiseException('入口未写入正确目标：' + Values[I].Key + ' / ' + Values[I].Name);
      Log('已核实入口：' + Values[I].Key + ' / ' + Values[I].Name);
    end;
end;
