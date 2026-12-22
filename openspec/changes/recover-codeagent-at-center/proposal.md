# Proposal

## Why

中心用完整客户请求试探恢复，长流式回答会让同节点其余并发闲置。所有节点同时试探时，中心可能持续返回 503。

## What Changes

只升级中心。临时故障改为定时短请求，合并并发失败，限制退避，支持全员不可用时加速、跨节点并行、成功立即放行和分阶段诊断。保留业务时限及额度、权限保护。

## Capabilities

### New Capabilities

无。

### Modified Capabilities

- `codeagent-model-sharing`：补充 CS-07 中心主动恢复规则。

## Impact

复用已支持逐模型资格的节点及现有 WS 调用；不改变节点、本机验证和客户端协议。探测消耗实际额度，不计客户请求及均衡次数。
