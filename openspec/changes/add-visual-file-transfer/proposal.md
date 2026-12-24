# Proposal

## Why

在企业明确允许用远程画面传递文件、但不能直接传文件的环境里，用户需要从 Linux 向 Windows 单向传送一个文件。远程画面可能不如本地清晰，用户不需要调参。

## What Changes

发送端只交付一个可执行文件 `jchsend`，正式支持 Windows、Ubuntu 26 和 CentOS 7.9，均无需 GPU。复制到有执行权限的用户目录即可使用，无需安装。Linux 在该目录中运行：

```sh
./jchsend /home/user/file.zip
```

- 回车直接弹出只显示动态码的窗口；Windows 在同一目录运行 `jchsend C:\文件\file.zip`。唯一参数是文件绝对路径，支持任意类型、最大 100 MB。关窗结束。若程序已在 `PATH` 中，可省略 `./`。
- Windows 在「开发 → 视觉传输」框选一次，自动接收、纠错、校验和保存。进度、速率和预计剩余时间只在 Windows 显示。接收页在框选按钮上方常显风险提示：「严禁将文件外发至互联网。仅在明确获准的场景下使用视觉传输。」不加确认弹窗，不改变接收流程。
- 自研针对屏幕直接框选的二维编码。只要求同等条件下理论净速率高于标准 QR，不做实机测速或多方案竞赛。

## Capabilities

### New Capabilities

- `visual-file-transfer`：单文件、零配置、纯画面传输与本机验收。

### Modified Capabilities

- `application-contract`：P-02 增加接收入口，P-06、P-07 仅为独立 Linux 发送命令增加例外。

## Impact

Windows 接收页独立于截图 OCR。发送端支持 Windows、Ubuntu 26 与无 GPU 加速的 CentOS 7.9（含已有 X11 图形会话），方便本机直接测试。所有验收项均可在当前机器完成，不要求内部环境、真实远程桌面或用户代测。
