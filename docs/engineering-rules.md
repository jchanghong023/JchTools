# 工程专项约定

命令和代码路径以项目根目录为准。各节按[共用规则](../.omp/RULES.md)中的场景独立查阅。

## 构建与缓存

Windows 使用 `x86_64-pc-windows-msvc`、VS C++ Build Tools 和 Windows SDK。构建 `cargo build`，运行 `cargo run --bin JchTools`。

- 单轮固定工具链、目标、profile、特性、flags、链接器及判据；换链接器前验证完整质量门兼容性。性能字段见 `crates/foundation/src/perf.rs`。

## 静态检查

- 静态检查与 UT 各用独立清单双向核对全工作区 Cargo 元数据，拒绝旧布局残留。
- `scripts/` 和 `e2e/` 共用 Ruff 检查与格式、basedpyright、固定例外及联网和证书检查，不收集或运行验收。

## 验收报告与计时

- 按 P-24 分项报告，保留 `.tmp/e2e-<唯一编号>/report.json`，不并入 P-23。编译与验收分计，整批常规 5 分钟、单流程 60 秒仅作提醒。

## 工具与界面

- 新工具在 `crates/foundation/src/tool_catalog.rs` 登记身份、页面和策略，接入 `ui/` 真实页面，导航保持通用。统一后台和 `jchocr` 不注册为 GUI 工具。
- Slint 颜色用 `ui/theme.slint` 的 `Design`，子项自身宽度不得绑定 `root.width` 或 `parent.width`。按 H-08、U-04 维护必要元数据，仅在同名操作难以区分时补稳定标识，不含用户数据，不泄密或绕过操作限制。

## 应用下载

- 应用下载只用 `download-http`。除 P-16 直连安装包外，每次调用 `system_proxy::read`，逐目标建 `Download::new(url, &proxy)`，不受环境代理或脚本支配。用 `get`，流式回退用 `request`、`fallback_once`。逐跳查来源、`valid_redirect`、凭据和次数；更新不跳转、不自动换源。

## 代理与证书回归

- 保留 ureq 一次写完整 CONNECT 头的修复。换库或升级时全包 UT 核对内容和客户端写入次数。隔离回归覆盖无代理、仅系统代理、区域切换、例外、环境冲突、CONNECT 拒绝、企业重签、未知 CA、错域、过期、吊销、降级及取消。

## 品牌与状态目录

- 名称、图标或状态目录变化同步 Cargo、资源、UI、注册表、脚本、CI、README 和规格。品牌只用 `python scripts/make-icon.py` 维护和生成，`--check` 核对像素，静态检查另核对来源与产物。

## 装配与打包

- 按 [README](../README.md#从源码构建)、P-23 和 XB-10 装配。`scripts/prepare-dev.ps1 -Debug:$false` 生成完整原生调试目录，不安装、不发布。`scripts/package-windows.ps1` 默认 Release。`BUILD-INFO.json` 不证明生成或安装。

## 需求编写与校验

1. 保留编号、语义和验收条件，用 `### Requirement:`、SHALL/MUST、`#### Scenario:` 和 WHEN/THEN。优先复用已有域，新增能力同步[共用规则](../.omp/RULES.md)、README 和静态检查登记；入口、命令或纪律变化同步[共用规则](../.omp/RULES.md)。
2. 查看 `openspec list --specs`，分别运行 `openspec validate --specs --strict --no-interactive` 和 `openspec validate --changes --strict --no-interactive`。
