# CodeAgent 本地 Token 维护

## Purpose

定义 JchTools 的CodeAgent 本地 Token 维护及其可观察结果、约束、例外和验收边界。独立本地凭据维护工具，同时遵守全局安全、界面和日志要求；本地同步不联网，业务测试按 P-03 执行。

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

每台电脑 MUST 固定每 30 分钟执行一次凭据刷新，先运行 `codeagent -p hello`，仅成功退出后立即按 CA-02、CA-03 同步。周期只读，不提供暂停、关闭或修改入口，旧开关和间隔不生效。

#### Scenario: 定期和立即刷新
- **WHEN** 到达周期或用户点击立即同步
- **THEN** 两者执行同一流程。测试使用当前用户临时目录下的 JchTools\codeagent-refresh，按需创建，不回退到其他目录；60 秒超时或取消时终止命令及子进程。测试未成功不得读取并写入新凭据。手动操作不重置周期。

### Requirement: CA-05

凭据维护 MUST 在统一后台内保持单实例，不依赖定时调度、模型共享开关或进入凭据维护页。

#### Scenario: 启动和关窗
- **WHEN** 每台电脑主窗口首次显示
- **THEN** 自动启动或复用后台，维护服务启动即刷新一次，随后按固定周期执行。仅登录不触发；关闭窗口不停止，重开不重复触发。打开维护页可连接或启动后台。共享 SQLite 不可用时保持锁和周期，恢复后补写最新安全状态。

#### Scenario: 托盘退出
- **WHEN** 用户从托盘退出整个应用，并完成 XB-23 所需确认
- **THEN** 停止维护和后续刷新，保留已有凭据。重新启动仍按固定规则执行，不补跑停机期间的周期。

### Requirement: CA-06

凭据维护页 MUST 显示后台状态、固定周期、最近检查时间、结果、注册表更新情况和失败详情，保留测试本机及立即同步操作。未检查不显示已同步。界面、日志、控制台、状态及回执不含凭据、命令输出或业务正文。

#### Scenario: 业务测试失败
- **WHEN** 无法准备工作目录、启动失败、超时或非零退出
- **THEN** 显示业务测试失败、具体原因及可用的系统错误码或退出码，明确未同步，保留原凭据。

#### Scenario: 同步失败
- **WHEN** 测试成功但读取、解析、解密或注册表操作失败
- **THEN** 明确显示凭证同步失败、失败步骤和安全的具体原因，保留原凭据；两阶段失败后都继续下次周期。

### Requirement: CA-07

JchTools MUST 遵守本条行为：读取或解密失败只报告去敏错误，保留已有注册表 Token，后续按间隔继续检查。

#### Scenario: CA-07 完整行为与适用边界
- **WHEN** 用户打开 CodeAgent 页面、后台检查凭据或安装器执行维护退出，且涉及本条规定的条件
- **THEN** 读取或解密失败只报告去敏错误，保留已有注册表 Token，后续按间隔继续检查。

### Requirement: CA-08

JchTools MUST 遵守本条行为：用户确认安装后按 P-20 自动结束目标安装的统一后台（含 CodeAgent 模块），不以该模块空闲或自然退出为安装前提。卸载仍须先安全退出。

#### Scenario: CA-08 完整行为与适用边界
- **WHEN** 用户打开 CodeAgent 页面、后台检查凭据或安装器执行维护退出，且涉及本条规定的条件
- **THEN** 安装时通过内部维护入口按 P-20 直接结束目标安装所属后台，核实镜像和单实例锁释放；仍有文件占用时按 P-21 整套换位。卸载删除文件前仍须请求目标后台安全收尾、自然退出并等待镜像与单实例锁释放，未能完成时明确阻止卸载，不强杀其他进程。此入口不是用户 CLI，不改变 CA-05 的普通 GUI 关闭后继续维护行为，不删除凭据或已有注册表 Token。

<a id="轻量验收"></a>

**轻量 UT 覆盖**

- 合成密文以替身加密层往返为原 UTF-8；错误密文失败且已有值不变（真实 DPAPI 不在 UT 内调用）。
- 以替身存储证明 `REG_SZ` 更新与相同 Token 不写入，不读写真实注册表。
- 以替身后台入口与临时 SQLite 覆盖单实例判定、固定周期与 GUI 退出后状态不变；并发状态查询不妨碍首次启动，共享 SQLite 暂时争用期间保持同一实例并在恢复后继续检查；不打印 Token。
- UT 覆盖页面状态数据（安全状态、检查时间与结果）及两阶段失败的安全详情；真实页面显示不在 UT 内运行。
- 以临时目录与替身资格覆盖维护退出后旧镜像可替换或删除的路径逻辑；普通 GUI 退出仍不停止后台状态，维护失败不得冒称安装或卸载完成。
