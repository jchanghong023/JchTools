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
#if !FileExists(SourceDir + "\JchTools.exe") || !FileExists(SourceDir + "\JchTools.Background.exe")
#error "SourceDir 必须包含同批构建的前台和统一后台"
#endif
#if FileExists(SourceDir + "\snap-ocr-worker.exe")
#error "旧截图宿主只用于安装迁移，不得进入载荷"
#endif
#define PayloadExclude "jchocr.exe"
#define CliDigest GetSHA256OfFile(SourceDir + "\jchocr.exe")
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
#define AppIdentifier ReviewRemediationAppId
#else
#define InstallLocationKey "Software\JchTools"
#define SnapRunKey "Software\Microsoft\Windows\CurrentVersion\Run"
#define SnapApprovalKey "Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run"
#define UpdateAppIdKey "Software\Classes\AppUserModelId\JchTools.Update"
#define UpdateProtocolKey "Software\Classes\jchtools-update"
#define UninstallKey "Software\Microsoft\Windows\CurrentVersion\Uninstall\{6F4A2B9C-8D3E-4C71-9A5B-0E2D7C8F1A34}_is1"
#define AppIdentifier "{6F4A2B9C-8D3E-4C71-9A5B-0E2D7C8F1A34}"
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
; 不继承旧版卸载日志中无条件清理 WindowsApps 和递归删除资源的记录。
UninstallLogMode=overwrite
; P-05：个人使用，安装到当前用户目录，全程不弹 UAC。
PrivilegesRequired=lowest
DisableProgramGroupPage=yes
#ifdef ReviewRemediationRoot
SetupMutex=Local\JchTools.Setup.{#ReviewRemediationAppId}
#else
SetupMutex=Local\JchTools.Setup
#endif
ChangesAssociations=yes
; 由产品的空闲交接持有维护租约；禁用 Restart Manager 的全局关闭和重启。
CloseApplications=no
RestartApplications=no
SetupLogging=yes
UninstallLogging=yes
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
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
; 只维护本安装的程序和登记，保留用户数据与资产。
UninstallDisplayIcon={code:ProgramDir}\JchTools.exe

; 简体中文语言文件 vendor 自 Inno Setup 官方仓库（jrsoftware/issrc main 分支
; Files/Languages/ChineseSimplified.isl，适用于 Inno Setup 6.5.0+；来源与
; 许可见 THIRD_PARTY_NOTICES.md）。不同安装来源的 Inno 不一定自带该文件，
; 随仓库分发并按脚本相对路径引用：文件缺失即编译失败（fail-closed）。
[Languages]
Name: "chinesesimplified"; MessagesFile: "ChineseSimplified.isl"

[Messages]
ReadyLabel1=请先保存工作。程序和后台均确认空闲后才会安装。如果还有任务，请等待任务结束并正常退出，再重新安装。
ErrorReplacingExistingFile=无法替换文件。请关闭占用该文件的程序后重试。若仍失败，请取消安装，切勿跳过，以免混用新旧版本。%n

[Tasks]
; P-05：桌面快捷方式默认创建（用户可取消勾选）。
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"
Name: "quicklaunchicon"; Description: "添加到快速启动栏"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
; 此入口只由安装器在临时目录执行，不额外交付。
Source: "{#SourceDir}\JchTools.exe"; DestDir: "{tmp}"; DestName: "JchTools-maintenance.exe"; Flags: dontcopy
Source: "close-installed-processes.ps1"; DestDir: "{tmp}"; Flags: dontcopy
; 以包内清单和文件摘要判断卸载归属，不删除用户后来放入的文件。
Source: "close-installed-processes.ps1"; DestDir: "{code:ProgramDir}"; Flags: ignoreversion uninsneveruninstall
Source: "{#SourceDir}\*"; DestDir: "{code:ProgramDir}"; Excludes: "{#PayloadExclude}"; Flags: ignoreversion uninsneveruninstall recursesubdirs
Source: "..\resources\app.ico"; DestDir: "{code:ProgramDir}"; DestName: "app-{#PackageSuffix}.ico"; Flags: ignoreversion uninsneveruninstall
#ifdef ReviewRemediationRoot
Source: "{#SourceDir}\jchocr.exe"; DestDir: "{#ReviewRemediationRoot}\WindowsApps"; Flags: ignoreversion uninsneveruninstall; Check: InstallCli
#else
Source: "{#SourceDir}\jchocr.exe"; DestDir: "{localappdata}\Microsoft\WindowsApps"; Flags: ignoreversion uninsneveruninstall; Check: InstallCli
#endif

[Run]
Filename: "{code:ProgramDir}\JchTools.exe"; Description: "立即运行秒启工具箱"; Flags: nowait postinstall skipifsilent; Check: LeaseReleased

[Code]
#include "maintenance.iss"
#include "transaction.iss"
#include "lifecycle.iss"
