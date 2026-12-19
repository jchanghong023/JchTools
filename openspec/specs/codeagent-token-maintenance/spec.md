# CodeAgent 本地 Token 维护

## Purpose

定义 JchTools 的CodeAgent 本地 Token 维护及其可观察结果、约束、例外和验收边界。独立本地凭据维护工具，同时遵守全局安全、界面和日志要求；不调用 PowerShell，不联网。

各能力同时遵守[应用全局与共用规格](../application-contract/spec.md)，工程纪律见[AGENTS.md](../../../AGENTS.md)。本文为已批准需求，不记录实现状态或测试通过状态；未实现不撤销要求，历史授权不授予当前执行权限。

## Requirements

<a id="行为"></a>

**行为**

### Requirement: CA-01

JchTools MUST 遵守本条行为：注册独立「CodeAgent」GUI 页面，归「开发」，复用现有设计令牌和控件。

#### Scenario: CA-01 完整行为与适用边界
- **WHEN** 用户打开 CodeAgent 页面、后台检查凭据或安装器执行维护退出，且涉及本条规定的条件
- **THEN** 注册独立「CodeAgent」GUI 页面，归「开发」，复用现有设计令牌和控件。

### Requirement: CA-02

JchTools MUST 遵守本条行为：Rust 读取 `%USERPROFILE%\.cac\.credentials.json` 的 `idaasOAuth.xAuthToken`，Base64 解码后调用 Windows `CryptUnprotectData`，附加熵 NULL、CurrentUser 作用域，解密结果按 UTF-8 解析。

#### Scenario: CA-02 完整行为与适用边界
- **WHEN** 用户打开 CodeAgent 页面、后台检查凭据或安装器执行维护退出，且涉及本条规定的条件
- **THEN** Rust 读取 `%USERPROFILE%\.cac\.credentials.json` 的 `idaasOAuth.xAuthToken`，Base64 解码后调用 Windows `CryptUnprotectData`，附加熵 NULL、CurrentUser 作用域，解密结果按 UTF-8 解析。

### Requirement: CA-03

JchTools MUST 遵守本条行为：写入当前用户 `HKCU\Environment\JCH_CODEAGENT3_X_AUTH_TOKEN`，类型为 `REG_SZ`；与当前值一致时不写入，变化时立即更新。

#### Scenario: CA-03 完整行为与适用边界
- **WHEN** 用户打开 CodeAgent 页面、后台检查凭据或安装器执行维护退出，且涉及本条规定的条件
- **THEN** 写入当前用户 `HKCU\Environment\JCH_CODEAGENT3_X_AUTH_TOKEN`，类型为 `REG_SZ`；与当前值一致时不写入，变化时立即更新。

### Requirement: CA-04

JchTools MUST 遵守本条行为：自动同步默认开启，每 60 秒检查；GUI 可修改正整数秒间隔，持久保存，后台采用新间隔。

#### Scenario: CA-04 完整行为与适用边界
- **WHEN** 用户打开 CodeAgent 页面、后台检查凭据或安装器执行维护退出，且涉及本条规定的条件
- **THEN** 默认每 60 秒检查；GUI 可修改正整数秒间隔，持久保存，后台采用新间隔。

#### Scenario: 自动同步与立即同步
- **WHEN** 用户在凭据维护页暂停、恢复自动同步或点击「立即同步凭证」
- **THEN** 自动同步开关和间隔按用户持久化。关闭后停止周期检查，恢复后按已保存间隔检查。无论开关状态如何，立即同步都执行一次 CA-02、CA-03 的本地检查，并显示真实结果，不改变开关，不调用模型或触发定时刷新。

### Requirement: CA-05

JchTools MUST 遵守本条行为：凭据维护在统一后台内保持单实例，独立于 GUI 和其他工具的启停；GUI 关闭后仍按自动同步开关决定是否周期检查，不受 GUI 任务停止逻辑影响。

#### Scenario: CA-05 完整行为与适用边界
- **WHEN** 用户打开 CodeAgent 页面、后台检查凭据或安装器执行维护退出，且涉及本条规定的条件
- **THEN** 凭据维护在统一后台内保持单实例，独立于 GUI 和其他工具的启停；GUI 关闭后仍按自动同步开关决定是否周期检查，不受 GUI 任务停止逻辑影响。打开 CodeAgent 页面启动或连接该后台，不要求另行运行命令。共享 SQLite 暂时不可用时保留最后有效开关和间隔并按其维护凭据，不释放单实例锁；存储恢复后补写最新安全状态。

#### Scenario: 暂停不停止其他服务
- **WHEN** 用户暂停本地自动同步或重新打开窗口
- **THEN** 不停止单实例后台、中心、共享节点或定时任务，不删除或重写现有凭据；重开不自行恢复已暂停的同步。

#### Scenario: 托盘退出
- **WHEN** 用户从托盘退出整个应用，并完成 XB-23 所需确认
- **THEN** 停止凭据维护和后续周期检查，按原有处理边界收尾，不清除凭据或保存的开关、间隔。正常重新打开或登录后按原有效设置运行，不因关窗、暂停或临时 CLI 操作改变这些设置。

### Requirement: CA-06

JchTools MUST 遵守本条行为：页面显示后台运行状态、最近检查时间和结果，不显示 Token；日志、控制台、状态记录及错误信息禁止包含 Token 明文。

#### Scenario: CA-06 完整行为与适用边界
- **WHEN** 用户打开 CodeAgent 页面、后台检查凭据或安装器执行维护退出，且涉及本条规定的条件
- **THEN** 页面显示后台运行状态、最近检查时间和结果，不显示 Token；日志、控制台、状态记录及错误信息禁止包含 Token 明文。

#### Scenario: 凭据维护页
- **WHEN** 用户进入凭据维护页或检查完成
- **THEN** 顶部展示同步状态和开关，依次显示最近检查、最近结果、注册表更新和异常信息。底部左侧提供间隔与保存，右侧提供测试本机和立即同步。未检查不显示已同步，失败保留原有注册表 Token，错误信息不含凭据。

### Requirement: CA-07

JchTools MUST 遵守本条行为：读取或解密失败只报告去敏错误，保留已有注册表 Token，后续按间隔继续检查。

#### Scenario: CA-07 完整行为与适用边界
- **WHEN** 用户打开 CodeAgent 页面、后台检查凭据或安装器执行维护退出，且涉及本条规定的条件
- **THEN** 读取或解密失败只报告去敏错误，保留已有注册表 Token，后续按间隔继续检查。

### Requirement: CA-08

JchTools MUST 遵守本条行为：安装升级替换文件前、卸载删除文件前，安装器通过内部维护入口请求目标安装的统一后台安全收尾（含 CodeAgent 模块）并自然退出并等待释放需替换或删除的镜像与单实例锁；未能完成时明确阻止该次替换或卸载，不强杀其他进程。

#### Scenario: CA-08 完整行为与适用边界
- **WHEN** 用户打开 CodeAgent 页面、后台检查凭据或安装器执行维护退出，且涉及本条规定的条件
- **THEN** 安装升级替换文件前、卸载删除文件前，安装器通过内部维护入口请求目标安装的统一后台安全收尾（含 CodeAgent 模块）并自然退出并等待释放需替换或删除的镜像与单实例锁；未能完成时明确阻止该次替换或卸载，不强杀其他进程。此入口不是用户 CLI，不改变 CA-05 的普通 GUI 关闭后继续维护行为，不删除凭据或已有注册表 Token。

<a id="轻量验收"></a>

**轻量 UT 覆盖**

- 合成密文以替身加密层往返为原 UTF-8；错误密文失败且已有值不变（真实 DPAPI 不在 UT 内调用）。
- 以替身存储证明 `REG_SZ` 更新与相同 Token 不写入，不读写真实注册表。
- 以替身后台入口与临时 SQLite 覆盖单实例判定、持久间隔与 GUI 退出后状态不变；并发状态查询不妨碍首次启动，共享 SQLite 暂时争用期间保持同一实例并在恢复后继续检查；不打印 Token。
- UT 覆盖页面状态数据（安全状态、检查时间与结果）及保存间隔的后台可观察值；真实页面显示不在 UT 内运行。
- 以临时目录与替身资格覆盖维护退出后旧镜像可替换或删除的路径逻辑；普通 GUI 退出仍不停止后台状态，维护失败不得冒称安装或卸载完成。
