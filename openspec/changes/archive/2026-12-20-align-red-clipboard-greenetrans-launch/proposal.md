## Why

黄区转发与红区粘贴板使用同一个 GreeneTrans 客户端。用户确认现有通道可覆盖红区粘贴板的固定 ZIP，要求取消工具箱自身对普通启动和上传额外设置的注册表前置条件。

## What Changes

- 红区粘贴板手动启动后直接使用现有 GreeneTrans 上传路径，不因本机没有额外的注册表策略而阻止启动或正常上传。
- 固定文件名、原通道及客户端、已有权限和服务端拒绝、回执未确认时停止后续同名上传的保护均不变。仅普通工具改动，独立真实验收仍执行原有前置检查。

## Capabilities

### Modified Capabilities

- `red-zone-clipboard`：修改 RCB-01 与 RCB-04，区分日常启动条件、客户端拒绝及未确认保护。
- `application-contract`：P-03 的红区粘贴板条目不再要求工具箱独立核实通道和覆盖授权；仅沿用现有获准 GreeneTrans 客户端、通道及固定位置，拒绝时不得绕行。

## Impact

红区粘贴板和共用 GreeneTrans 适配层。WeLink 黄区转发、剪贴板监听时机及包协议不变。
