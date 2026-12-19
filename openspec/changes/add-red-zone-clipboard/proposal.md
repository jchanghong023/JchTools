# Proposal

## Why

Windows 用户希望用原生 `Ctrl+C` 把最新一份文字或图片交给现有 GreeneTrans 通道，不需要切换到 WeLink 群或在工具页重复粘贴。工具箱只负责 Windows 端打包和上传，红区如何接收及粘贴不在本变更范围内。

## What Changes

- 在「开发」下新增独立工具「红区粘贴板」，提供「启动」「停止」按钮；默认关闭。用户明确启动后，现有托盘后台才监听当前 Windows 会话的系统剪贴板。关主窗口不停止监听，点击「停止」或退出工具箱才结束；普通启动和登录自启不恢复监听。
- 每 5 秒最多发起一次上传。一个 5 秒窗口内连续复制只取最后一份；上传期间只保留一个可覆盖的最新待发项，不排队保存中间内容。
- 只接受纯文字或单张图片，不支持混合、文件或目录。两种类型都上传为固定保留名 `jchtools_red_clipboard_v1.zip`，不加时间戳，不产生远端历史文件；包内仅有一份 UTF-8 Markdown `clipboard.md` 或一张无损 PNG `clipboard.png`。
- 沿用 WeLink 黄区转发的同一获准 GreeneTrans 通道，只写该固定 ZIP 的专用远端位置，不提供地址、代理或凭据配置。页面提供最近上传记录，显示时间、内容类型、大小、结果与去敏失败原因；不显示剪贴板正文或图片，不提供红区回执。
- 不修改 WeLink 群消息转发、收件规则或既有 Git「跨机剪贴板」，不依赖 OMP，也不开发红区接收、解包或写剪贴板功能。

## Capabilities

### New Capabilities

- `red-zone-clipboard`：从 Windows 当前会话采集最新的单一类型剪贴板内容，并经原获准 GreeneTrans 通道上传同名 ZIP。

### Modified Capabilities

- `application-contract`：P-02 登记独立工具；P-03 新增仅适用于本功能的自动剪贴板上传例外，保留其他联网规则。

## Impact

涉及 Windows Slint 工具页和注册表、既有托盘后台及 Windows 剪贴板接入、单项 ZIP 格式和 GreeneTrans 共用上传模块。远端获准通道需支持同名覆盖及固定文件名预留；这是部署前提，不由本机测试替代，也不作为本机开发任务。本次仅提交需求提案，不改产品实现或已批准主规范。
