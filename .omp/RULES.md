# JchTools 共用规则

用户使用产品、决定需求；代理负责设计、实现、验证和维护。规范用语遵循 RFC 2119。子目录只补充本域规则。下文命令和代码路径以项目根目录为准。

## 1. 开始任务

1. 从 [README](../README.md#需求与工程入口) 选域，遵守相关规格、[全局约束](../openspec/specs/application-contract/spec.md)及交叉引用。仅 `openspec/specs/` 是批准基线。
2. 核对并保留已有改动，确认验证基线和未运行项。行为变化先看 §7，缺陷先复现，可信基按 §8 拆分。
3. 按影响和授权验证。纯文档只查内容、差异、引用和需求保留，不构建或测试产品。

## 2. 临时文件

测试、截图、日志、下载及中间产物放在 `.tmp/<用途>-<唯一标识>/`，不直接写 `.tmp/` 根，不提交、不打包。内置 `tempfile`、`std::env::temp_dir()` 夹具和 crate 内 UT 夹具样例除外。不复用或清空他人目录，用毕只清理本轮自建目录。真实用户目录优先用副本验证。（无执法点 · 软法）

## 3. 构建与验证

Windows 使用 `x86_64-pc-windows-msvc`、VS C++ Build Tools 和 Windows SDK。构建 `cargo build`，运行 `cargo run --bin JchTools`。

### 离线单元测试（P-12）

- 改动或验证产品逻辑时自主运行唯一入口 `python scripts/ut.py`。按 P-12 每轮全测 24 个包，逐包报告覆盖率和未覆盖行，不选测、不复用旧结果。包变化同步 `scripts/ut_impl/workspace.py` 和此处数字。
- 修缺陷 MUST 先写修复前失败的回归 UT。严格执行 P-12 隔离、断言和失败判据，只替换外部边界，不测接线或源码，不留后门或改变生产调用、校验、超时和取消语义。不靠删改或跳过测试换取通过，必要变更在提交中说明。不重复维护验收矩阵。

### 静态检查与证据边界

- 独立运行 `python scripts/static_check.py`。与 UT 各用独立清单双向核对全工作区 Cargo 元数据，拒绝旧布局残留。
- `scripts/` 和 `e2e/` 共用 Ruff 检查与格式、basedpyright、固定例外及联网和证书检查，不收集或运行验收。
- UT 验证可模拟行为，静态检查核对结构，装配核验实物，互不代替。真实登录、注册表生效、桌面与驱动、异机排障、升级卸载另获授权并单列。（真实系统部分：无执法点 · 软法）
- 保留有效 `target/` 和增量缓存，不按时间或目录名判废，不用 `cargo clean` 伪造提速。单轮固定工具链、目标、profile、特性、flags、链接器及判据；换链接器前验证完整质量门兼容性。性能字段见 `crates/foundation/src/perf.rs`。

### 端到端验收（P-24）

- 唯一入口 `python scripts/e2e.py` 默认只读常规计划，空计划或无匹配非零退出。列计划不授权、不算通过。禁止直接调用 pytest。
- 明确获准才加 `--run`。增量编译并只运行本轮 Cargo 确认的主程序；压力记录专项需后台时用 `scripts/prepare-dev.ps1 -Offline -Debug:$false` 完整组装。失败或产物不明即停，不回退旧文件。仅显式 `--payload DIR` 跳过编译。
- 按 P-24 和各域限制复用本机日常流程，不预建无场景框架。
- 严守 P-24 隔离与收尾规则。常规验收仅操作本轮合成资料和已核实的本轮窗口；避开 H-06 时用工作树外独占可销毁目录。同桌面串行，目标不明、锁屏、失焦或用户介入即停，结果未知不重发。
- P-24 专项须另获授权，以 `--run --special --condition KEY` 选择单个完整流程。不得自动换环境或提权。本机为非生产开发机，获准重置按 P-20、P-21、P-24 核实归属、空闲和结果。卸载默认保留数据，清除须独立明确授权，禁止越界删除。其他无法安全恢复的高风险操作不执行。
- 按 P-24 分项报告，保留 `.tmp/e2e-<唯一编号>/report.json`，不并入 P-23。编译与验收分计，整批常规 5 分钟、单流程 60 秒仅作提醒。证据不含秘密、业务正文或界面截图，外观由人工判断。

## 4. 实现约定

- 只实现当前需求。注释、错误和界面文案用中文。
- 按 P-10 和[日志规范](../LOGGING.md)逐项核验外部交互，用 UT 覆盖可模拟的成功与失败。新增或修改运行路径须满足[异机排障标准](../LOGGING.md#异机部署排障标准)，仅凭默认日志即可定位故障。严禁记录认证秘密和业务正文，缺证据不算通过。（无执法点 · 软法）
- 新工具在 `crates/foundation/src/tool_catalog.rs` 登记身份、页面和策略，接入 `ui/` 真实页面，导航保持通用。统一后台和 `jchocr` 不注册为 GUI 工具。
- Slint 颜色用 `ui/theme.slint` 的 `Design`，子项自身宽度不得绑定 `root.width` 或 `parent.width`。按 H-08、U-04 维护必要元数据，仅在同名操作难以区分时补稳定标识，不含用户数据，不泄密或绕过操作限制。

### 4.1 联网、代理与证书（P-03、P-09、P-10）

- 改联网功能先列明各出口的发起者、触发条件、目标、凭据范围、跳转、超时、取消和失败处理，含脚本及子进程。未经 P-03 许可不新增来源。`network_policy` 配合人工核对动态调用及外部工具；新入口先审查并补回归，不为过检扩白名单。
- 应用下载只用 `download-http`。除 P-16 直连安装包外，每次调用 `system_proxy::read`，逐目标建 `Download::new(url, &proxy)`，不受环境代理或脚本支配。用 `get`，流式回退用 `request`、`fallback_once`。逐跳查来源、`valid_redirect`、凭据和次数；更新不跳转、不自动换源。
- 按 P-09 验证系统信任链并限制重试。禁内置企业根、关闭验证、降级、握手或证书失败后直连、重发写操作。记录脱敏目标、路由、验证策略、状态、失败阶段和两次错误，不记签名参数。
- 保留 ureq 一次写完整 CONNECT 头的修复。换库或升级时全包 UT 核对内容和客户端写入次数。隔离回归覆盖无代理、仅系统代理、区域切换、例外、环境冲突、CONNECT 拒绝、企业重签、未知 CA、错域、过期、吊销、降级及取消。
- Git 和跨机剪贴板按 G-17 对重写后 URL 共用 `system_proxy_default`。WeLink 按 MB 用 WinHTTP 内网直连，CodeAgent 按 CS-08 隔离内网与网关。内网认证头不发外网代理。保留外部工具原生配置，不改用户全局设置。
- 构建下载复用 `scripts/windows_network.py`、`scripts/windows-download.ps1`。只向许可目标认证，令牌不打印、不入命令行，离线流程不联网探测。

## 5. 打包与交付

- 名称、图标或状态目录变化同步 Cargo、资源、UI、注册表、脚本、CI、README 和规格。品牌只用 `python scripts/make-icon.py` 维护和生成，`--check` 核对像素，静态检查另核对来源与产物。
- 按 [README](../README.md#从源码构建)、P-23 和 XB-10 装配。`scripts/prepare-dev.ps1 -Debug:$false` 生成完整原生调试目录，不安装、不发布。`scripts/package-windows.ps1` 默认 Release。`BUILD-INFO.json` 不证明生成或安装。CI 只编译打包，不发布、不跑测试或质量门。
- 正式发布另获授权，按 E-04、E-07 分渠道运行 `python scripts/publish-cnb.py --release` 或 `python scripts/publish-github.py --release`。保留缓存，不回下载 EXE。仅新 CNB 发布可选 `--include-linux`。续办只用本渠道原件和原范围，仅 CNB 可单修索引。GitHub 仅原件不可恢复且另获授权才可 `--supersede`。Debug 快照不更新正式索引。

## 6. 验证与提交记录

- 分项提供本轮环境、命令、退出码、关键结果、失败明细及未验证范围。UT、静态检查、E2E、构建和各渠道发布互不替代。提交按需附复现命令、修复前失败摘要、合同或可信基变更理由。
- P-23 按源码提交关联独立证据。工作区不净、提交不符、报告缺失或摘要不符时不得归到正式原件。构建记录不追写交付结果。按 E-04 核验各渠道回执，成功须附本机记录和版本链接；GitHub 另附公开附件摘要与最新指向，CNB 另附正式索引匿名回读证据。（真实发布授权与人工确认：无执法点 · 软法）

## 7. OpenSpec 需求维护

1. 增删改需求文档（含提案及规格）前 MUST 单独取得本次明确授权，开发或修复授权不含文档。（无执法点 · 软法）
2. MUST NOT 增删改基线未记录的行为。缺依据先停，获文档授权后在 `openspec/changes/<名称>/` 写 `proposal.md` 和可验收的增量规格。只有用户明确批准才更新基线及交叉引用，之后再实施。修复规格偏差或仅改实现不新建需求，不削弱规格。（无执法点 · 软法）
3. 保留编号、语义和验收条件，用 `### Requirement:`、SHALL/MUST、`#### Scenario:` 和 WHEN/THEN。优先复用已有域，新增能力同步本共用规则、README 和静态检查登记；入口、命令或纪律变化同步本共用规则。
4. 查看 `openspec list --specs`，分别运行 `openspec validate --specs --strict --no-interactive` 和 `openspec validate --changes --strict --no-interactive`。

## 8. 可信基隔离

可信基包括根目录 `AGENTS.md`、承接其共用约束的 `.omp/RULES.md`、`openspec/` 原生需求与配置、`scripts/` 下的 `ut.py`、`ut_rustc.rs`、`static_check.py`、`e2e.py`、`ut_impl/`、`static_check_impl/` 及仓库根下的 `e2e/`。

可信基独立提交并说明理由，MUST NOT 与产品实现（根包清单与构建脚本、`apps/`、`crates/`、`ui/`、`resources/`、`installer/`、交付脚本和工作流）同提交。纯需求引注修正不算产品实现变更。（无执法点 · 软法）

新增 `MUST` 同步落实执法脚本，否则标注「无执法点 · 软法」。`SHOULD` 每月审计软法。
