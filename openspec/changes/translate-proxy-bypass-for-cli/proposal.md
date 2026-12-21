# Proposal

## Why

Windows 代理过滤列表与 curl 的 `NO_PROXY` 语法不同。目前遇到 `<local>` 等不能等价转换的项就跳过整份列表，其他可用规则也无法同步，且没有补入 CodeAgent 中心。三站命令行测速的错误摘要还把解析失败和连接失败合并，不能据此把故障归因于例外列表。

## What Changes

- 分别按 Windows 和 curl 的语法展示、解析和比较例外。同步时转换可表达项；有无法转换的项时保留原有有效命令行例外，列出跳过项和原因。
- 在用户确认的命令行例外中补入 CodeAgent 固定中心 `10.242.201.214`，不写端口、不扩大到整个内网、不改 Windows 系统过滤列表。
- 让命令行测速失败摘要直接说明 curl 退出码、失败阶段及可确认的路径，不另发请求。

## Capabilities

### New Capabilities

无。

### Modified Capabilities

- `proxy-management`：调整 PM-02、PM-04 的例外比较和同步策略，细化 PM-08 的测速失败诊断。

## Impact

涉及代理配置转换、代理管理页的诊断与确认、CodeAgent 固定地址复用及系统 curl 测速日志。保持系统代理关闭时只读、仅确认后写用户环境变量、新终端生效。无新增依赖、代理设置入口或联网目标，不改变 Git 配置及 CodeAgent 服务行为。
