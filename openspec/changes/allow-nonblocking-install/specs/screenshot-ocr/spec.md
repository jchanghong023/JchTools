# Spec Delta

## MODIFIED Requirements

### Requirement: O-33

JchTools MUST 遵守本条行为：随 JchTools 安装包交付独立控制台程序 `jchocr.exe`，供其他程序和 AI Agent 调用，不打开 GUI，不增加 MCP、HTTP 服务或另一套配置。

#### Scenario: O-33 完整行为与适用边界
- **WHEN** 用户使用截图 OCR、其后台、结果窗口或 jchocr 图片识别入口，且涉及本条规定的条件
- **THEN** 随 JchTools 安装包交付独立控制台程序 `jchocr.exe`，供其他程序和 AI Agent 调用，不打开 GUI，不增加 MCP、HTTP 服务或另一套配置。安装包将命令程序复制到当前用户的 `%LOCALAPPDATA%\Microsoft\WindowsApps` 目录，该目录是 Windows 默认已有的 PATH 目录；不新增、删除或改写用户或系统 PATH，不写入需要管理员权限的 Windows 系统目录。安装完成后，已运行的终端及其他当前用户程序也能直接执行 `jchocr`，无需重启终端或设置环境变量。升级自动覆盖本工具的命令程序，卸载由安装器移除其安装的命令程序。

#### Scenario: 命令入口被占用或冲突
- **WHEN** 覆盖安装时 WindowsApps 中本安装的命令被占用，或同名命令属于其他程序或归属不明
- **THEN** 本轮把新版命令和其他程序文件一并部署。自动替换可确认归属且已释放的本安装命令；仍被占用时在释放后自动补齐本安装入口，更新前重新核实归属。不接管其他程序或未知命令，不改 PATH，不把未更新的入口标为新版，不阻塞主程序安装，不另行弹错或返回安装错误码。
