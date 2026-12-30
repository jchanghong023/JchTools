# 秒启工具箱

Windows x64 桌面工具箱，用于批量解压、整理文件、截图识字和转换文档。

**[下载安装包（GitHub Releases）](https://github.com/jchanghong023/JchTools/releases)** · [功能与需求索引](#需求与工程入口) · [从源码构建](#从源码构建)

## 快速上手

安装后从开始菜单打开「秒启工具箱」。升级前请保存工作。首次解压或整理目录时，**先用副本试跑，避免永久删除原件**。

- 截图识字：按 `Ctrl+Alt+O` 框选文字。只复制图片用 `Ctrl+Alt+C`。
- 转换文档：在「转 Markdown」选择文件或目录。转写音视频前，先到「设置 → 共享组件与下载 → 音视频转写」补齐组件。
- 管理后台：打开「设置 → 应用后台」查看状态和自启设置。要完全停止工具箱，右键托盘图标选择「退出」，不要只关窗口。
- 检查更新：打开「关于」。不在公司网络时，可设置 Windows 用户环境变量 `JCHTOOLS_UPDATE_SOURCE=CNB`，从托盘退出后重启。恢复默认时删除变量并重启。

使用内网功能前，请查看[凭据维护、模型共享与使用统计说明](docs/codeagent-sharing-background.md)。仅在可信网络发布文件，传送资料前请确认已获授权。

### 命令行图片识别

安装后打开终端，替换示例中的图片路径即可试用：

```powershell
jchocr "C:\图片\截图.png"
jchocr --help
```

## 需求与工程入口

已批准的需求以 [OpenSpec](openspec/specs/) 为准。按下表查看各工具的使用条件、限制和异常处理。

| 类别 | 规格 |
|---|---|
| 应用 | [全局约束、后台、安装与更新](openspec/specs/application-contract/spec.md) · [共享推理引擎](openspec/specs/shared-inference/spec.md) |
| 文件 | [递归解压](openspec/specs/recursive-extraction/spec.md) · [目录整理](openspec/specs/directory-organization/spec.md) · [文件服务器](openspec/specs/file-server/spec.md) |
| 文档与识别 | [截图 OCR 与 jchocr](openspec/specs/screenshot-ocr/spec.md) · [转 Markdown](openspec/specs/markdown-conversion/spec.md) · [MD 整理](openspec/specs/markdown-organization/spec.md) |
| 传输 | [跨机剪贴板](openspec/specs/cross-clipboard/spec.md) · [视觉传输](openspec/specs/visual-file-transfer/spec.md) · [WeLink 黄区转发](openspec/specs/welink-forwarding/spec.md) · [红区粘贴板](openspec/specs/red-zone-clipboard/spec.md) |
| 开发 | [Git 工具](openspec/specs/git-file-publishing/spec.md) · [代理管理](openspec/specs/proxy-management/spec.md) · [CodeAgent 凭据维护](openspec/specs/codeagent-token-maintenance/spec.md) · [模型共享](openspec/specs/codeagent-model-sharing/spec.md) |
| 任务与监控 | [定时任务](openspec/specs/scheduled-tasks/spec.md) · [会议预约](openspec/specs/meeting-booking/spec.md) · [系统压力记录](openspec/specs/system-pressure-logging/spec.md) |

[开发、验证与发布约定](AGENTS.md) · [诊断日志](LOGGING.md) · [许可证](LICENSE) · [第三方许可](THIRD_PARTY_NOTICES.md)

## 从源码构建

Windows x64 需要 Rust 1.98.1 或更高版本（MSVC 工具链）、Visual Studio C++ Build Tools 和 Windows SDK。在仓库根目录执行：

| 目的 | 命令 |
|---|---|
| 获取完整 7-Zip | `./scripts/fetch-7zip.ps1` |
| 仅调试主界面 | `cargo run --bin JchTools` |
| 组装含后台和运行资产的调试目录 | `./scripts/prepare-dev.ps1`（Debug）或 `./scripts/prepare-dev.ps1 -Debug:$false`（Release） |
| 缓存打包工具 | `./scripts/prepare-windows-build.ps1` |
| 生成本地安装包 | `./scripts/package-windows.ps1`（默认输出到 `dist/`） |

完整调试时，从脚本打印的 `payload` 目录运行 `JchTools.exe` 或 `jchocr.exe`。缓存齐备后，组装和打包可加 `-Offline`。调试目录无需 Inno Setup，打包使用 Inno Setup 6.5.4。

### 开发入口

- [桌面入口](apps/desktop/main.rs) · [前台逻辑](crates/gui/) · [主界面](ui/app.slint) · [工具目录](crates/foundation/src/tool_catalog.rs) · [后台](apps/background/) · [命令行 OCR](apps/jchocr/)
- 独立视觉发送端：Windows 运行 `./tools/jchsend/build.ps1`，Linux 运行 `./tools/jchsend/build.sh`。用 `jchsend` 加文件绝对路径启动。
- 本机端到端验收依赖（Python 3.13）：`python -m pip install pytest pywinauto pywin32 psutil`。执行前按[验收约定](AGENTS.md#端到端验收p-24)取得授权。
- 发布后如需重新汇总本机证据，运行 `python -m scripts.release_evidence <交付日志路径> --output <新摘要路径>`，无需重新发布。

<a href="https://slint.dev/"><img src="https://raw.githubusercontent.com/slint-ui/slint/v1.19.1/logo/MadeWithSlint-logo-whitebg.png" alt="Made with Slint" width="128"></a>
