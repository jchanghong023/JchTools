# Proposal

## Why

CentOS 7 用户需要下载免安装的 `jchsend`，无需自行编译；同版工具箱和发送端应能分别取得。

## What Changes

- CNB 新的正式发布用同一次源码和完整版本交付 Windows 安装包与 CentOS 7.9 x86_64 的独立 `jchsend` 二进制。Linux 二进制不放入 Windows 安装包，不打包 X11 库，不要求 GTK 或 OpenGL；运行仍需可用的 X11 会话和系统 X11 客户端库。
- 两份原件确认完成后才推进现有 Windows 正式索引；断点续办复用原件，不重编、不覆盖。Debug 快照、GitHub 发布、Windows 更新机制不变。

## Capabilities

### Modified Capabilities

- `application-contract`：增加 CNB 正式发布的 Linux 配套交付条件。

## Impact

限本机 CNB 正式发布脚本，需有可运行 Linux 构建脚本的 x86_64 WSL。下载坐标为 `jchsend-centos7-x86_64/<版本>/jchsend-centos7-x86_64-<版本>.bin`。本变更不触发真实发布。