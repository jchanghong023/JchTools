# Proposal

## Why

旧的 `NO_PROXY` 可能直接含有 Windows 通配符，合并会因格式错误而中断，也会把已从系统移除的例外带回命令行。用户已明确要求按系统列表覆盖，不合并旧值。

## What Changes

- Windows 过滤列表非空时，仅按该列表生成命令行例外；格式错误、额外网段或全直连的旧值都不阻止覆盖。无等价写法的项单列。
- 仅系统列表为空时保留既有的 CodeAgent 中心兜底。继续先预览、再确认、只写用户级环境变量。

## Capabilities

### Modified Capabilities

- `proxy-management`：PM-02、PM-04 的比较目标及覆盖条件。

## Impact

确认后只在旧命令行列表中存在的例外会被移除，不修改 Windows 过滤列表，也不增加网络请求。
