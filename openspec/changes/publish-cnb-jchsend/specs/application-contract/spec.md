## ADDED Requirements

### Requirement: E-07 CNB 正式发布随附 CentOS 7 发送端

CNB 新的正式发布 SHALL 同时交付 Windows 安装包及同一源码提交、同一完整版本的 CentOS 7.9 x86_64 单文件 `jchsend`。两者用独立 Maven 坐标，不改变 Windows 安装包内容、正式索引格式或客户端下载行为。Debug 快照、隔离发布和 GitHub 发布继续只交付 Windows 安装包。

#### Scenario: 新版成对确认
- **WHEN** 发布者发起新的 CNB 正式发布
- **THEN** 持锁确认两份产物及各自 POM 的目标坐标未占用；本轮保留两份原件和记录并核对长度及摘要。Linux 原件须是 x86_64 ELF，直接依赖系统 glibc 和 X11，要求的 glibc 版本不得高于 2.17。不回下载 Windows 安装包；匿名回读并校验 Linux 原件。两份原件均确认后才推进现有正式索引并报告下载地址。

#### Scenario: 失败后恢复
- **WHEN** 构建或核验失败、任一上传未确认，或发布者续办、仅修复索引
- **THEN** Linux 原件未确认不得推进配套发布的索引。续办只补同一次记录的缺项，索引修复不得重传任何原件，存在内容冲突时停止。配套交付前创建的原记录仍按原来的 Windows 单件恢复规则处理。