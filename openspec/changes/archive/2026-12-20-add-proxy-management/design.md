# Design

## Context

- 页面通过 `SystemProxy` 只读接口展示 Windows 手动代理，不改变既有应用选路。
- 全仓没有读取持久环境变量（HKCU/HKLM `Environment`）的生产代码；进程环境只有 `logging::environment_var`。Git 代理生产代码只有 `crates/git-tools/src/git_tools/proxy.rs` 的子进程缺省注入，不读不写 `http.proxy`/`https.proxy`。
- `jchtools_git_tools::find_git` 已公开（按 PATH 绝对目录找 `git.exe`）；`run_git*` 为模块私有。
- 统一下载客户端 `Download::get` 在代理连接失败时会自动直连回退一次，`Download::request` 返回未发送的请求构建器，可在不回退的前提下发请求。
- GUI 已依赖 `jchtools-git-tools` 与 `jchtools-foundation`；`download-http` 特性目前由 `jchtools-assets` 间接开启。
- 约束见 proposal.md 与 PM 分区规格；P-09/P-10/G-17 的既有行为不得改变。

## Goals / Non-Goals

**Goals:**

- 三处配置的真实快照（系统代理、持久环境、Git 生效）与系统代理开启时的一致性判定。
- 环境变量用户级直写与 Git 全局直写，写入结果可验证、可在页面上确认。
- 用两条路径的真实请求区分“系统代理路径断”与“命令行路径断”。

**Non-Goals:**

- 不修改系统级环境变量、系统代理本身、任何仓库的本地 Git 配置。
- 不做实际联网结论判定（单站失败不等于配置错误），不增加自定义测试目标。
- 不改变应用自身下载与 Git 工具缺省代理的既有选路和回退策略。

## Decisions

### 1. 基础层新增只读接口与持久环境模块，判定逻辑放基础层纯函数

`SystemProxy` 增加 `http_endpoint`/`https_endpoint`/`socks_endpoint` 与例外原始列表 getter（仅展示与转换用）。新增基础层模块负责：读 HKLM `SYSTEM\CurrentControlSet\Control\Session Manager\Environment` 与 HKCU `Environment` 的 REG_SZ/REG_EXPAND_SZ 值，按大小写不敏感合并（用户级覆盖同名系统级，保留来源）；写仅限 HKCU（`RegSetValueExW`/`RegDeleteValue`），写后广播 `WM_SETTINGCHANGE`（"Environment"）。纯函数负责代理地址规范化比较、例外与 `NO_PROXY` 的双向规范化集合比较、期望环境变量集合生成。GUI 层（`crates/gui/src/gui/proxy_management.rs`）只组装页面状态并执行子进程/网络动作。

备选的注册表直读放 GUI 被否：判定要单测且其他调用方可能复用，放基础层更合适。

### 2. 一致性比较规范化后再比对

代理地址规范化后比较，日志只记去敏端点。Windows `*.suffix` 与 curl `.suffix` 等价，但 Windows 精确 DNS 名、`<local>` 不能改写成 curl 的后缀或 `localhost`。无法等价转换就保留已有 `NO_PROXY` 并说明，不写近似规则。

### 3. Git 经 git 命令读带来源、写全局，不直接改配置文件文本

复用系统 Git。全局只编辑 HTTP 和 HTTPS 共用的 `http.proxy`；Windows 两种协议选用不同端点时不一键写入。读取带作用域和来源；保存和清除后读回，不把多值错误当成功。仓库诊断先按 `origin` 的协议和专用配置，再按 URL 匹配通用配置；诊断命令不联网。

备选直接编辑 `~/.gitconfig` 被否：会绕过 Git 自身对文件格式与锁定的处理，且找不到 Git 时行为不一致。

### 4. 延迟测试双路径分开实现，禁止系统路径自动回退

系统路径使用统一下载客户端，不转跳、不重试、不直连回退。命令行路径只使用 Windows 系统目录的 curl，不读取 curl 默认配置，不继承可改变目标或信任链的环境变量，按持久代理变量选路。六条路径并行、完成即显示；取消保留已完成项并隔离该批次的迟到结果。

备选 PowerShell 子进程被否：更重且其请求默认走系统代理而非环境变量，与命令行口径不符。

### 5. 页面进入即加载、动作走后台线程、确认在页内完成

进入页面或刷新时在后台重读配置。环境变量先显示旧值和新值，确认时重读，配置变化便取消写入并刷新；系统级残留只提示，不代用户修改。Git 保存后刷新页面。仅 Windows 注册工具，GUI 显式启用统一下载客户端。

## Risks / Trade-offs

- [写入用户环境变量后，已打开终端与本工具箱子进程仍用旧环境] → 页面明示持久值已更新、当前进程值可能过期；测试的命令行路径按持久值构造子进程环境，不受当前进程旧值影响。
- [`NO_PROXY` 与 `ProxyOverride` 语义不完全同构] → 不能等价时，不同步 `NO_PROXY`，其余可同步项照常预览。
- [Google/GitHub 在部分网络下不可达] → PM-07 只报现象不判配置错误，Baidu 作对照；测试目标固定不增加。
- [代理凭据明文显示] → 按确认需求页面原样显示；日志端继续脱敏，凭据不入本地日志。
- [旧版 Windows 无 curl.exe] → 命令行路径显示不可用原因，系统代理路径照常。
- [广播环境变量变更失败] → 写入注册表本身即对新进程持久生效，广播失败只影响已打开的 Explorer 子进程，页面注明重新打开终端。

## Migration Plan

无数据迁移。回滚 = 移除注册表中的「代理管理」工具与页面、恢复基础层新增接口（均为新增，不改变既有路径）；用户环境变量与全局 Git 配置的变更由用户在页面上再次同步/清除或手动恢复，应用不保存额外备份。
