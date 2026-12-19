# JchTools 协作约定

用户使用产品、决定需求；代理负责设计、实现、验证和维护。规范用语遵循 RFC 2119。子目录仅补充本域规则。

## 1. 开始任务

1. 从 [README 需求入口](README.md#需求与工程入口) 选择功能域，只读相关规格、[全局约束](openspec/specs/application-contract/spec.md)及交叉引用。`openspec/specs/` 是唯一已批准基线；实现看源码，验收看本轮证据。
2. 先确认工作区已有改动、验证基线和未运行项。保留无关内容，不覆盖其他会话的工作。用户可见行为变化先按 §8 处理；缺陷先按 §3.2 复现。
3. 按影响和当次授权做最小充分验证。改动涉及产品与可信基时先按 §9 拆分。

## 2. 临时文件

- 测试、验证、截图、日志、下载和中间产物放在仓库 `.tmp/`，用 `python scripts/make_tmp.py workspace` 建目录。内置 `tempfile`、`std::env::temp_dir()` 夹具和 `tests/` 长期样例除外。
- `python scripts/make_tmp.py testdata` **先清空目标目录**。只有验证拒绝 Git 根目录时才加 `--git`。处理用户真实目录前优先用副本验证。
- `.tmp/` 不提交、不打包。只清理本会话创建的目录；确认无其他会话使用时才可运行 `python scripts/make_tmp.py clean`。（无执法点 · 软法）

## 3. 构建与测试

### 3.1 本地环境
Windows 需要 `x86_64-pc-windows-msvc`、VS C++ Build Tools 和 Windows SDK。运行 `cargo run --bin JchTools`，构建 `cargo build`。隔离测试显式启用 `test-hooks`，生产和打包禁用。

### 3.2 测试验收纪律

- 修复缺陷 `MUST` 先写能在修复前失败的回归测试。仅有修复后通过不算完成。偶发失败要查因并记录，不得静默重跑到绿。
- 不得为通过而删除、改名、放宽测试或增加 `#[ignore]`、平台门禁。确需变更时用 `python scripts/static_check.py --update-test-baseline` 更新 `scripts/test-baseline.json` 并在提交中说明理由；平台门禁另注明原因。
- 验证 Rust 产品的成功与关键失败路径，不测试 Python、PowerShell 脚本或测试工具自身；保留 Python 驱动的产品验收、静态与类型检查。合同测试标注需求编号，每条合同至少有一个测试引用；引用不等于断言或执行证据。
- 引擎、删除路径、解压安全或用户可见行为有实质变化时，`SHOULD` 由独立代理复核。要求真实结果的场景不能用编译、模拟或无崩溃代替。CodeAgent 模拟网关、真实网关和发布包分别验收。
- UI 验证优先不占用鼠标。按 [e2e.md](e2e.md) 隔离状态、CodeAgent 凭据和注册表。无头 MCP 不替代真实窗口；真实桌面需另行授权，抢占鼠标或焦点还须用户当次明确要求执行该文档。（无执法点 · 软法）

### 3.3 验收方法（怎么测试、怎么验收）

纯文档修改只检查内容、差异、引用和需求保留，不构建或测试产品。功能修改按影响选测。下表仅用于独立完整 Windows 验收，不在普通提交或影响范围门后自动追加。

| 场景 | 完整验收证据 |
|---|---|
| 基线 | 根 workspace、`optional/snap-ocr-core`、`optional/snap-ocr-worker` 各自全量 nextest 和 doctest，加 `python scripts/static_check.py`；默认过滤真实桌面 |
| 引擎、解压、删除、路径安全 | 基线 + `scripts/acceptance.ps1 -WithEngine` + `tests/gui_flow.rs` |
| UI 源或 GUI 装配 | 基线 + `tests/gui_flow.rs` + `scripts/gui_smoke.py` 的 S1–S4、S18 两档窗口布局断言 |
| 递归解压 | 测试数据 → GUI 开始、确认、完成 → 核对 X、适用 H/S 及共用附录 |
| 目录整理 | 测试数据 → GUI 分析、计划、确认、执行 → 核对 C、适用 H/S 及共用附录 |
| 转 Markdown、截图及共享引擎 | 按 T、O、XB 分别核对真实引擎、模型、媒体和桌面链路 |
| 打包、发布、引擎捆绑 | slowtest 完整打包、安装包 内容校验、干净目录运行；桌面和发布另授权 |

手工基线在上述三个目录分别执行 `cargo nextest run --all-targets --features test-hooks --test-threads $threads` 和 `cargo test --doc --features test-hooks`，逐条记录退出码。PowerShell 设 `$threads = [Math]::Max(1, [Math]::Min(28, [Environment]::ProcessorCount))`。

独立入口 `powershell -NoProfile -File .\scripts\acceptance.ps1` 可加 `-WithEngine`、`-WithPackage`。`-WithDesktopTests`、`-WithGuiSmoke`、`-WithMarkdownAcceptance` 不代表授权。

### 3.4 三级测试门与执行权限

按 [P-12、P-15](openspec/specs/application-contract/spec.md) 执行 `python scripts/test_gate.py`：

| 参数 | 范围 |
|---|---|
| `fastcheck` | 静态、类型、格式和编译，不运行测试 |
| `fulltest --authorized` | 上述检查及受影响的 Windows 非打包产品测试。全程离线；引擎、模型或缓存缺失报 FAIL / UNVERIFIED，不联网补齐 |
| `slowtest --authorized` | 相同受影响功能覆盖只执行一次，按范围在线准备、发布构建及本地安装包校验 |

- `fulltest`、`slowtest` 每次运行 `MUST` 获当次明确授权，直接执行内部阶段同样受限。`--authorized` 仅声明授权。真实桌面、真实模型调用、CI、远程流水线及发布分别授权。三级门不触发 CI、远程流水线、发布、ComputerUse、全局鼠标或焦点抢占测试。（无执法点 · 软法）
- 由上游 cargo-delta 与 Cargo 依赖图选包，报告动态输入盲点。分析失败、基线不可信或工具缺失时报 FAIL / UNVERIFIED，仅继续无依赖的全局静态检查。只有原生确认全包受影响或明确授权完整验收才跑全量。
- 选中包的适用测试每轮实跑，不复用旧成功结果。阶段失败后继续可运行部分，保留失败明细和本轮独占日志，汇总范围、数量和耗时。不清空其他记录；未运行的独立项不算通过，也不因此判门失败。
- fulltest 固定使用 `C:\Users\jiang\Documents\xberg-test\xberg-cli-x86_64-pc-windows-msvc`。`E:\xberg` 只读参照接口，`MUST NOT` 构建或产出测试、发布物。（无执法点 · 软法）

### 独立真实环境验收（P-19 至 P-22）

`realtest` 是单独启用的原生 Rust 单元测试，不属于三级门、CI、发布或定时任务。用户主动执行 `cargo realtest` 即授权 README 列出的本轮操作（含真实模型和写入）；代理不得因实现、编译或过往许可代为实跑。自动发现真实配置，不要求测试变量或逐项确认。禁止测试私聊或用生产消息作载荷。普通 Git 只用 cppcode.git 的 test，跨机剪贴板只用经核定的私有 p2p 的 jch-clipboard。不可确认安全则跳过并报告未验证，未确认写入禁止重试。不得把真实测试特性引入生产构建或替换已有测试。

### 3.5 缓存与性能

保留有效 `target/` 与增量缓存，不按时间或目录名判废，不用 `cargo clean` 伪造提速。单轮保持工具链、目标、profile、特性、flags、链接器及判据一致；换链接器前验证完整质量门兼容性。性能字段见 `crates/foundation/src/perf.rs`。

## 4. 实现约定

- 只实现当前需求。注释、错误和界面文案用中文；关键步骤与异常按 P-10 和 [日志规范](LOGGING.md) 记录。
- 全部外部交互（含外部程序、API、IPC、环境变量、注册表及代理配置）强制执行 P-10。默认本地日志必须能独立还原每次请求、返回、异常、处理决定及最终结果。个人本地诊断不匿名化，保留真实身份和非秘密配置，严禁记录认证秘密和业务正文。按 [外部交互验收](LOGGING.md#外部交互验收) 逐项核验。当前为文档要求，自动执法待实现。
- 开发机与部署机分离，重新部署成本高。新增或修改运行路径时，MUST 把[仅凭默认日志定位故障](LOGGING.md#异机部署排障验收)作为交付验收条件：无需登录部署机、附加调试器、提高日志级别或重新部署复现，即可定位到故障环节、可确认的原因及最终结果。缺少关键证据不得判通过；真实部署场景未跑则单独标为未验证。（无执法点 · 软法）
- GUI 入口 `src/main.rs` → `crates/gui/src/gui.rs`。新工具在 `crates/gui/src/registry.rs` 注册，接入 `ui/` 真实页面，保持导航通用。`crates/jchocr/` 是独立 CLI，不注册为 GUI 工具。
- Slint 颜色用 `ui/theme.slint` 的 `Design`。子项自身宽度不得绑定 `root.width` 或 `parent.width`，避免绑定环。

### 4.1 联网、代理与证书（P-03、P-09、P-10）

- **先确认出口。** 新增或修改联网功能时，列明发起者、触发条件、目标、凭据范围、允许的跳转、超时、取消和失败处理。覆盖元数据、文件、后台任务、脚本和子进程。未经 P-03 许可不得新增来源。用 `python scripts/static_check.py` 的 `network_policy` 检查常见客户端和绕过写法。发现新入口先审查并补回归，不能仅为通过检查扩白名单。
- **应用 HTTP(S) 下载。** 使用 `jchtools_foundation` 的 `download-http` 特性和 [download_http::Download](crates/foundation/src/download_http.rs)。每次操作重新读取 [system_proxy::read](crates/foundation/src/system_proxy.rs)，按每个实际目标创建 `Download::new(url, &proxy)`，普通 GET 用 `get`。需连同响应体处理回退的流式下载用 `request` 和 `fallback_once`。业务层只提供超时、取消、来源与内容约束，不自行建客户端、读环境代理或覆盖证书策略。尊重 Windows 当前用户手动代理、按协议配置、通配符及 `<local>`。不固定地区、地址或端口，不依赖用户运行代理脚本，不让进程环境覆盖该选路。需要跟随跳转时逐跳检查来源、`valid_redirect`、凭据与次数上限。应用更新拒绝全部跳转。
- **代理隧道。** 部分企业网关对分多次写入的 CONNECT 请求头不应答。保留 [ureq 的 CONNECT 修复](vendor/ureq-3.6.0/src/unversioned/transport/connect.rs)，先组装完整请求头再交给传输层。升级或替换 HTTP 库时，运行 `cargo test -p jchtools-assets --lib update_connect_submits_complete_headers_in_one_write`，核对请求内容和写入次数。TCP 可能自行分段，不能用服务端读取次数代替客户端写入次数。
- **HTTPS 身份。** 使用系统信任链，验证签发者、主机名、有效期和握手签名。吊销信息暂不可用按平台尽力检查，已知吊销仍拒绝。禁止关闭验证、内置企业根证书、接受任意证书或降级到 HTTP。证书失败立即停止，不因握手或证书失败直连重试。代理 CONNECT 返回 502、503、504 时，公共层在剩余连接时间内重建一次隧道。只有 P-09 允许的代理连接或传输失败可直连一次。不得重复发送写操作。记录脱敏目标、路由、验证策略、状态、失败阶段及两次错误，不记录凭据、签名参数或正文。
- **按协议隔离。** Git 工具和跨机剪贴板按实际重写后的 URL 共用 [system_proxy_default](crates/git-tools/src/git_tools/proxy.rs)。按 G-17 保留 Git 及环境显式设置、凭据、TLS 和 SSH 校验，仅为 HTTP(S) 子进程补缺，不强制直连。WeLink 按 MB 使用 WinHTTP 内网直连，CodeAgent 按 CS-08 保持内网 HTTP/WS 与固定 HTTPS 网关边界。内网认证头不得发给外网代理。浏览器、凭据助手、Cargo 和 CI 等外部工具保留其原生配置，不改用户全局设置。
- **下载脚本。** 构建机 Python 复用 [windows_network.py](scripts/windows_network.py)，PowerShell 复用 [windows-download.ps1](scripts/windows-download.ps1)。认证只给许可目标。不得将令牌打印或置于命令行，离线流程不得为探测而联网。
- **回归。** 覆盖无代理、仅有 Windows 代理、区域切换、例外、冲突环境变量、CONNECT 拒绝、企业 CA 重签、未知 CA、错误域名、过期或吊销、重定向降级及取消。使用隔离代理与测试根，不改真实注册表或信任库。按 §3.4 执行授权范围内的验证，区分模拟、Windows 实机与公司网络结果。静态检查无法覆盖动态调用和外部工具内部行为，仍需人工核对。

## 5. 打包与交付

- 产品名、二进制名、图标或状态目录变化时，同步 Cargo、资源、UI、注册表、脚本、CI、README 和规格。
- [打包](README.md#从源码构建)使用 `scripts/package-windows.ps1`，默认 Release、关闭 `perf-tracing`。`-Debug` 同时切换主程序、jchocr 和截图后台并启用已有埋点与日志，不控制 Xberg 的性能开关。安装包 的 `BUILD-INFO.json` 记录模式与性能开关。Debug 耗时不代表发布版。
- CI 只编译、打包或发布，不运行测试或质量门；成功不代表功能验收。

## 6. 验证与提交记录

报告本轮环境、命令、退出码、关键结果及未验证范围。缺环境或未执行明确标注，局部通过不等于完整验收。提交按变更性质附复现命令和修复前失败摘要、合同或可信基变更理由、本地通过证据；宣称发布成功须附 release run 和版本链接。

## 7. 用户协作

先给结果和影响，再给证据。不要让用户写代码、写文档、读 diff 或代做回归。需要决策时给带推荐项的封闭选择、并排截图的是非判断或可直接复制的命令。

## 8. OpenSpec 需求维护

- 新增、删除或改变用户可见行为：先在 `openspec/changes/<名称>/` 写 `proposal.md` 和可验收的增量规格，用户明确批准后再更新 `openspec/specs/<能力>/spec.md` 和交叉引用。实现、登记或测试通过不代表批准。修复违约或仅调整实现不新建需求，不为迁就实现削弱规格。（无执法点 · 软法）
- 保留编号、有效语义和验收条件。用 `### Requirement:`、SHALL/MUST 和 `#### Scenario:` 的 WHEN/THEN。优先复用现有功能域；新增能力同步本文、README 需求入口和 `scripts/static_check_impl/misc.py` 的 `requirements_registry`。入口、命令或纪律变化同步本文。
- 共享推理按 XB 关联 T/O；CodeAgent 共享同时遵守 P-03、本机凭据维护与 ST-06。定时任务、会议预约、系统压力记录分别按 ST、MB、SPL 及适用的全局规则执行。
- 跨机剪贴板按 CC 与 P-03 执行，独立于逐文件提交工具。
- 红区粘贴板按 RCB 与 P-03 执行，沿用 WeLink 的同一获准 GreeneTrans 出口，不接管红区收件或跨机剪贴板。
- 代理管理按 PM 与 P-03/P-09/P-10 执行：以系统代理为准检查环境变量与 Git 全局代理，系统代理关闭时只显示不判定；直接写用户级环境变量与全局 Git 配置，不改变 G-17 的 Git 工具缺省行为。延迟测试仅用户点击后访问固定三站。
- WeLink 黄区转发按 WF 与 P-03 执行；独立页面启停，统一「设置」配置 DB Key，统一后台运行。OMP 源码仅作迁移参考。
- 查看 `openspec list --specs`。分别运行 `openspec validate --specs --strict --no-interactive` 和 `openspec validate --changes --strict --no-interactive`。结构通过不代表功能验收或执行授权。

## 9. 可信基隔离

可信基包括本文件、`openspec/` 原生需求与配置、`scripts/` 下的 `test-baseline.json`、`acceptance.ps1` 及 `static_check`、`gui_smoke`、`make_tmp`、`markdown_acceptance` 四组 `.py` 入口和对应 `_impl/` 目录。

同一变更 `MUST NOT` 同时修改可信基和产品实现（`src/`、`crates/`、`optional/`、`ui/`、`resources/`）。可信基独立提交并注明理由；纯需求引注修正不算产品实现变更。保留已有无关改动。（执法待落地）

新增 `MUST` 条款须同步落地执法脚本，否则标注「无执法点 · 软法」。`SHOULD` 每月审计软法。
