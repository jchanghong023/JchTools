# Proposal

## Why

缩短正式版发布后用户等待后台发现更新的时间。

## What Changes

自动检查间隔从 60 分钟改为 10 分钟，失败后也等下一个 10 分钟周期。首次启动或错过检查仍延迟 5 分钟，手动检查不变。

## Capabilities

### New Capabilities
无。

### Modified Capabilities
- `application-contract`：修改 P-16 的检查周期与防重复窗口。

## Impact

涉及后台调度、离线单元测试和 README。持续运行时每小时最多自动检查 6 次，仍只访问 CNB。
