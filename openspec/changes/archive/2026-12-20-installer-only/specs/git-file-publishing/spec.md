## MODIFIED Requirements

### Requirement: G-01

JchTools MUST 遵守本条行为：功能范围与导航：保留工具箱现有全部功能，左侧导航提供「Git 工具」独立导航项；点击进入 Git 工具页面。

#### Scenario: G-01 完整行为与适用边界
- **WHEN** 用户通过 Git 工具处理所选仓库的逐文件提交与推送，且涉及本条规定的条件
- **THEN** 功能范围与导航：保留工具箱现有全部功能，左侧导航提供「Git 工具」独立导航项；点击进入 Git 工具页面。当前 Git 工具只实现「逐文件提交并推送」一个功能，不提供分支管理、Tag、Git GUI、Commit 浏览、Clone、Pull 工具、Reset、Rebase GUI 或其他任何 Git 功能。仅使用 Windows 中用户已安装、由系统 `PATH` 按原有顺序解析到的 Git for Windows（`git.exe`），不固定 Git 版本，不从程序目录或所选仓库查找替代版本。安装包不随附 Git 及其运行组件，JchTools 不下载、安装或初始化 Git；找不到或无法运行系统 Git 时，明确提示用户安装 Git 并使其在 `PATH` 中可用，禁止启动本次 Git 任务，但不阻塞其他工具。配置与认证行为按 G-17 原样继承，不因调用系统 Git 扩张网络或任务范围。
