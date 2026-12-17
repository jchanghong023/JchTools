## Why

两台电脑需要通过现有私有 Git 仓库交换文字，不用手工处理转换、提交与下载。

## What Changes

- 增加独立的跨机剪贴板，发送前本地转换，接收后直接粘贴。
- 限定网络访问、专用分支与后台运行条件，不改变代码提交工具。

## Capabilities

### New Capabilities

- `cross-clipboard`: 编辑、发送和自动收取最新一份文字。

### Modified Capabilities

- `application-contract`: 增加导航项与仅限已配置仓库的网络例外。

## Impact

使用系统 Git、既有转换和 OCR 引擎及 Windows 剪贴板。正文不加密，须使用可信私有仓库；替换分支不保证服务器立即删除旧对象。
