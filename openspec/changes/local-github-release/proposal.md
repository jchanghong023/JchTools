# Proposal

## Why

GitHub 0.3.35 的[正式发布任务](https://github.com/jchanghong023/JchTools/actions/runs/52627334134)耗时 23 分 29 秒，无法利用 Windows 发布机已有的编译缓存。改为本地构建并直传 GitHub，可以复用 CNB 已在使用的构建环境，省去云端构建和工件中转；实际耗时以本地发布记录为准。

## What Changes

- **BREAKING**：GitHub 正式发布改用 `python scripts/publish-github.py --release`。移除 GitHub Actions 正式发布和续办入口，保留普通 Windows 云端编译打包工作流。
- 构建前核对仓库、发布权限、远端默认分支提交、版本及既有发布状态。复用本地 Cargo 缓存和已验证的资源，仍在线确认最新正式 Xberg，每次新发布只生成一份 Windows Release 安装包。
- 从本机直接向 GitHub 草稿上传安装包和 `SHA256SUMS.txt`。用 GitHub 返回的附件长度、SHA-256 和校验文件核对原件，不回下载 EXE；核对通过后才公开，确认最新版指向后再报告成功。
- 在本机保留 GitHub 原件、构建记录与交付日志。中断后用原件续办，不重编同版，不覆盖已有发布，不再要求 Actions 运行编号或工件。
- 两个渠道单独发起、单独确认。保持 CNB 发布、调试快照、可选 Linux 发送端及客户端更新来源不变。

## Capabilities

### New Capabilities

无。

### Modified Capabilities

- `application-contract`：修改 E-04，明确 GitHub 本地正式发布、草稿校验、公开确认和中断恢复的要求。

## Impact

涉及 Windows 共用打包入口、GitHub 发布脚本、正式原件记录与交付证据、工作流、相关静态检查及发布说明。发布机需要可用的 GitHub 发布权限并负责保管原件；历史公开版本和附件不迁移、不改写。此次变更不涉及应用程序功能，也不授权实际发布。
