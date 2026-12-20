# Proposal

## Why

项目只保留 Windows 安装版。当前打包、发布和验收都需要便携 ZIP，甚至在无法编译安装包时仍可生成 ZIP。

## What Changes

- **BREAKING** 后续版本仅生成、上传和支持安装版 EXE，移除便携下载、解包及修复说明。
- 安装器编译不可用时打包失败；保留免管理员安装、离线 OCR、升级和卸载能力。
- 不删除历史发布或用户已有文件，不影响工具处理 ZIP。

## Capabilities

### New Capabilities
无。

### Modified Capabilities
- `application-contract`：安装版为唯一交付和打包验收对象。
- `git-file-publishing`：仅安装包适用不捆绑 Git 的要求。
- `markdown-conversion`：保留安装后的转换能力及验收。
- `meeting-booking`：保留同一用户多实例互斥。
- `screenshot-ocr`：统一安装版交付、修复和命令行入口。
- `shared-inference`：按安装版验证内置资产和配置发现。

## Impact

涉及 Windows 打包、CI、发布、验收脚本、设置提示、下载说明和工程约定。完整打包必须具备 Inno Setup。