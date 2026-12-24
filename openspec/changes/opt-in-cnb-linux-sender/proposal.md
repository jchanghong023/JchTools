# Proposal

## Why

通常只需要更新 Windows 工具箱，不应为每次 CNB 正式发布启动 WSL 或编译 Linux 发送端。

## What Changes

- `python scripts/publish-cnb.py --release` 默认只构建并发布 Windows 安装包，不检查 Linux 产物的目标坐标，也不启动 WSL。
- 只有新正式发布显式添加 `--include-linux`，才同时构建并发布同一源码提交、同一版本的 CentOS 7.9 x86_64 `jchsend`。已选择的配套产物没有确认时不得推进正式索引。
- Debug 快照、隔离联调、续办和索引修复不接受此参数。续办和索引修复仍以原记录确定产物，不重编。

## Capabilities

### Modified Capabilities

- `application-contract`：E-04 默认仅发布 Windows；E-07 改为显式选用的配套发布。

## Impact

仅影响本机 CNB 正式发布脚本。Windows 安装包内容、更新索引及客户端行为不变；不影响 GitHub 发布。
