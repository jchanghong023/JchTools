# Proposal

## Why

CNB 正式发布目前必须等待 GitHub Actions 构建并公开同版安装包。发布机可以更快完成本地构建，CNB 用户不应因 GitHub 构建或发布进度而等待更新。

## What Changes

- **BREAKING**：恢复在已登录 CNB 的 Windows 发布机运行 `python scripts/publish-cnb.py --release`，持锁确认 CNB 前序和版本可用后，在线构建一次 Release 安装包并保存本机原件与记录；CNB 成功不依赖 GitHub Actions、`gh`、同版 GitHub 发布或双端一致。
- 保留构建缓存和不可覆盖、不可回退的正式坐标。用本地摘要和上传成功回执推进索引，只读回小型元数据，不回下载安装包；失败可用本机原件续办。
- 保留原安装向导，自动解决短暂占用、已安全收尾的后台残留和多次升级后旧命令归属误判；不强杀活动任务或覆盖归属不明的文件。
- GitHub 保留独立可选的手动正式发布，两渠道不互相阻塞；从 GitHub 获取经批准的 Xberg、7-Zip 构建依赖仍遵守原有来源和最新正式引擎核验规则。
- 保留 Debug 快照、隔离发布、应用只从 CNB 更新，以及 P-22 共用组装和现有质量与交付约束。

## Capabilities

### New Capabilities

无。

### Modified Capabilities

- `application-contract`：调整 E-04 的正式构建来源、渠道独立性、CNB 核验与续办合同；按 P-17、P-20 处理可自动恢复的安装问题。

## Impact

影响 Windows 打包入口、CNB 发布脚本、GitHub 可选发布工作流和 README；不改变已发布版本和客户端下载来源。真实发布与点击升级仅作为本次获准的交付观察单列，不替代 UT 或增加常驻质量门。主规格和实现待方案获批后更新。
