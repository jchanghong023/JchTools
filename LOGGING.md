# JchTools 诊断日志约定

本文件说明 JchTools 第一方 Rust 进程共用的诊断日志与性能日志隔离约定、API 和运维用法。权威需求是 [P-10](openspec/specs/application-contract/spec.md)；实现和测试分别见 `crates/foundation/src/logging*`、`crates/foundation/src/perf.rs`。

## 1. 范围与边界

- 适用于 `apps/`、`crates/` 中接入 `jchtools-foundation` 的前台、统一后台、共享代理和 `jchocr`。截图是统一后台中的功能，不另设日志进程。不适用于 `vendor/`、生成物、测试夹具、`scripts/`，以及独立的性能日志目录和 GUI 内存运行日志（S-07/U-10）。
- 各入口共用同一日志基础设施，不另建日志框架或 sink；日志只观察现有业务结果，不为补日志改变返回结果、重试次数、超时、协议或取消语义。安装器的固定交接回执由应用读取后记入诊断日志；发布脚本的交付日记是单独的发布记录。
- 诊断日志用于运行期问题定位，不是报告导出。系统压力记录 CSV、定时任务执行日志导出与 GUI 运行日志分别属于对应功能。

## 外部交互核验标准

**强制要求，适用于全部现有和新增对接。** 可模拟的请求、返回与失败由离线隔离 UT 以替身依赖触发，核对默认配置下本地四份诊断日志（`debug.log`、`info.log`、`warn.log`、`error.log` 合读）。UT 不访问真实外部系统。按 P-24 另行获准的 E2E 只报告实际核验的链路，不替代 UT；需要关联诊断时只保留本机日志定位信息，不将整份日志、秘密、业务正文或界面截图纳入验收报告。日志应能回答谁在何时、以什么配置、对哪个目标做了什么，实际收到什么，哪一步为何失败，之后怎样处理，最终是否成功。

个人本地日志保留真实账号、Windows 用户名、计算机名、主机、IP、端口和完整路径。下文的去敏指保护认证秘密和业务正文，不对这些身份和定位信息匿名化。不得整批转储环境、注册表、命令输出或请求对象。凭据字段只记是否存在、是否改变及使用结果。日志可能含个人和内网信息，仅保存在本机。

### 每次交互应有的证据

用 `operation_id` 关联一次业务操作，用 `request_id` 区分逻辑请求，用 `attempt` 区分重试。请求与结果使用相同的三个值。记录可关联的父调用、时间和线程。每次尝试从发起或接收到返回或失败均有记录，业务结束时另能判断最终状态。保留现有事件名，字段含义在各组件间保持一致。

| 交互 | 请求和上下文 | 返回、错误与决定 |
|---|---|---|
| 外部程序、CLI | 程序实际路径、版本、工作目录、关键参数、环境覆盖、超时 | 是否创建、PID、退出码、输出量、可安全提取的错误和后续处置 |
| 网络、API、WebSocket | 方向、方法、实际主机端口、安全路径、关键参数、代理选择 | DNS、连接、TLS、传输、HTTP、业务校验各阶段的实际结果，逐跳决定及流中断位置 |
| IPC、SDK、组件、文件交接 | 对端、管道名或路径、接口、版本、命令、数据类型及大小 | 对端 PID、读写和解析结果、错误码、超时、重连或退出 |
| 环境变量 | 变量名、作用域、来源、读取或覆盖意图 | 实际非秘密值、缺失或为空、继承关系、最终采用值 |
| 注册表 | 根键、完整子键、值名、视图、类型、读写或删除意图 | 返回码、已知新旧值、权限及验证结果，区分写入和生效 |
| 代理 | 目标、客户端、候选配置、优先级、绕过规则、PAC 或自动发现 | 匹配依据、实际直连或代理端点、失败阶段、回退原因及最终路由 |

未知状态须说明原因。系统未暴露实际代理、对端没有响应或进程中断时，记录最后可确认的事实。日志本身的输出不得递归触发新的日志。诊断不得改变业务调用或额外读取秘密。

### 如何判定满足本标准

1. 在 UT 隔离运行中使用默认日志级别，以替身依赖覆盖成功和可模拟的失败，以及适用的重试、回退、取消与并发情况。为每个对接点记录 UT 覆盖范围与未覆盖项。
2. 核验者只读该轮四份本地诊断日志，应能按关联字段还原请求、返回、首次异常、处理决定及最终结果。不得依赖截图、界面提示、抓包、源码、对端日志或改动日志级别后重跑取得证据。
3. 核对真实身份、配置和目标是否保留，测试密码、令牌、授权码及正文是否完全未出现。遗漏请求或结果、错误串到另一请求、泄露秘密或只见笼统失败提示均不满足本标准。

例如，W3 登录跳转失败时，应能区分缺少 Location、来源或路径不允许、跳转超限和落点不符。代理问题应能区分未配置、环境变量覆盖、命中绕过规则和代理拒绝连接。注册表写入成功后子进程仍用旧值，应能确认进程继承了哪份配置，以及是否观察到新值生效。

## 异机部署排障标准

开发机与部署机分离，部署成本高。新增或修改运行路径时，在 UT 中用替身依赖和默认配置核验受影响的启动、后台和用户操作路径，覆盖成功、可模拟的失败，以及适用的超时、取消、重试或回退；不要求为核验重新部署。

只凭该轮四份本地诊断日志，核验者应能确认实际运行版本、服务与启动实例，串起操作或请求，找出最后确认成功的阶段、最早可观测的失败或中断位置、可得的错误类型与原始错误码、有效的非秘密配置及其来源、后续处置和最终结果。纯本地操作也适用，不限于外部对接。若根因在进程外或证据先天不可观测，明确最后已知事实、无法确认的事项及缺失证据，不把推测当作结论。

需要登录部署机、查看界面、打开调试日志开关、挂调试器、抓包或重新部署才能补齐本可记录的关键证据，不得判为满足本标准。真实部署场景不在 UT 覆盖内，单独标为未验证。仍沿用 P-10 的本地存储、去敏和保留边界，不新增日志上传或导出。

## 2. API 与写法

通过 `jchtools_foundation::logging` 使用共享 API：

| API | 用途与边界 |
|---|---|
| `init(state_dir: &Path) -> Option<Guard>` | 独立服务、代理和 CLI 的同步日志初始化；初始化后由调用方持有 Guard |
| `init_gui(override_dir: Option<PathBuf>) -> Option<GuiGuard>` / `GuiGuard::start(&self)` | GUI 窗口创建前接入内存队列；首屏交接后异步打开文件并写入，提前退出也会启动并刷盘 |
| `hold_for_process(guard: Guard)` / `flush_before_exit()` / `FlushOnDrop` | 进程级持有、正常或异常退出前刷盘；重复刷盘幂等 |
| `elapsed_ms(started: Instant) -> u64` | 单调时钟毫秒，饱和转换；不改变业务截止时间 |
| `safe_url(value: &str) -> String` | 只保留合法 URL 的 scheme/host/path，删除 userinfo/query/fragment；无效输入不回显 |
| `safe_error(value: &str) -> String` | 对已知凭据/URL 去敏且有界；不能当作模型、OCR、协议或终端正文的安全摘要器 |
| `operation_span(component, operation)` / `operation_span_with_id(component, operation, operation_id)` | 既有 operation span 关联；异步调用方按需用 `Instrument` 传播 |
| `new_operation_id() -> String` | 进程级 ID；不携带用户数据 |

事件使用已声明的 `tracing` 宏，字段名与 event 名保持稳定 snake_case：

```rust
use jchtools_foundation::logging;
use std::time::Instant;

let started = Instant::now();
let operation_id = logging::new_operation_id();
tracing::info!(
    component = "existing_component",
    event = "existing_operation_started",
    operation_id = %operation_id,
    "操作开始"
);
// 保留原有业务语句；仅在现有成功或失败分支记录真实结果。
tracing::info!(
    component = "existing_component",
    event = "existing_operation_completed",
    operation_id = %operation_id,
    elapsed_ms = logging::elapsed_ms(started),
    count = 2_u64,
    "操作完成"
);
```

已有 `std::io::Error` 的失败分支记录错误分类、原生码和耗时：

```rust
// error: &std::io::Error；复用操作开始时的 started 和 operation_id。
tracing::error!(
    component = "existing_component",
    event = "existing_operation_failed",
    operation_id = %operation_id,
    stage = "existing_stage",
    error_type = ?error.kind(),
    error_code = error.raw_os_error(),
    elapsed_ms = logging::elapsed_ms(started),
    "操作失败"
);
```

- 复用目标已有组件参数、事件族和真实统计；不虚构结果或为普通 helper、纯透传层堆叠重复事件。
- 每条事件按实际级别互斥写入对应分级文件（见第 4 节）。`ERROR` 记录导致当前操作失败的最终错误；`WARN` 记录可继续的异常、重试、退化或回退；`INFO` 只记录关键开始、成功结果、状态切换和结果摘要；`DEBUG` 记录逐次请求的常规细节，包括反复成功的配置读取、无变化的成功轮询、重复或逐步进度以及低层对接细节——降噪只改变级别，不删除逐请求证据。关键起止、状态变化、重试决定和最终失败不降级到 DEBUG。正常取消及预期内的可选能力缺失保持原级别，不因捕获到错误自动升级。
- `%` / `?` 会按文本处理，但调用方仍不得传入协议、模型、OCR、终端或文件正文。只有已知不含敏感正文的诊断文本才使用 `error = %logging::safe_error(...)`。
- panic hook 只记录 `payload_kind` 与源码位置等元数据并调用原 hook，不写 panic payload 或堆栈。普通事件不自动采集堆栈；不得为补日志新增 backtrace 捕获或改变错误传播。

## 3. 配置、格式与去敏

- `JCH_LOG_LEVEL` 去除首尾空白后按大小写无关的 `debug` / `info` / `warning` / `error` 选择阈值；未设置、非 Unicode、空或非法值（含 `warn`、`trace`）均为 DEBUG。默认放行 DEBUG/INFO/WARN/ERROR 四级且不采样（不含 TRACE）；显式有效的 INFO/WARN/ERROR 阈值仍按级别抑制低级事件。
- 放行目标：`jchtools` 按前缀匹配（`starts_with`，含后台二进制和库的 `jchtools_background`），`JchTools` 与 `jchocr` 按精确匹配或 `::` 子模块边界匹配；其他第三方 target 不放行。`RUST_LOG` 不接管诊断配置，性能层不读 `RUST_LOG`。阈值只过滤事件，INFO 操作 span 仍保留用于关联。
- 每条事件一行，行首为 UTC 微秒时间、实际角色名和级别，如 `2026-12-18T09:15:23.456789Z [工具箱后台] [INFO] thread_id=<线程> component=<组件> event=<事件名>`，随后是 span 链（`span_id`、`span` 及字段）和结构化字段，末尾为 `run_id=<不含 PID 的唯一启动标识>`。同一启动实例的 `run_id` 一致，靠它区分同角色不同实例、重启与 PID 复用；不再使用 `timestamp=` / `level=` / `pid=` 公共头，本进程 PID 不输出（IPC 等事件已有的对端 PID 字段不受影响）。主程序、统一后台、共享代理和 `jchocr` 按实际模式区分；无法识别时用实际进程名且不冒充主界面。截图、CodeAgent、定时任务、会议预约等按 `component` / `event` 定位，不能据组件名称推断另有进程。没有显式 `component` 时回退 metadata target 作为 `component`。
- 文本字段经去敏、有界（2,048 字节）并转义引号、反斜杠和控制字符；数值/布尔字段保持结构化。字段名命中密码、令牌、授权头、Cookie、session、credential 等敏感名时替换为 `[redacted]`。
- 不记录请求/响应/配置对象、无限 stdout/stderr、截图、OCR/提示/文件正文、认证头、密码/令牌/Cookie/私钥。除 ID、类型、长度、数量、状态、耗时和截断标记外，按 P-10 记录实际身份、目标、配置及非秘密请求和返回字段。URL 用 `safe_url` 后仍须剔除路径中携带的秘密。

## 4. 文件、容量与保留

主落点为 `<state_dir>/logs/`：`state_dir` 是应用原有的当前用户状态根，不是安装目录、进程工作目录或 Xberg 资产目录。主目录不可用时，生产回退到 `%LOCALAPPDATA%\JchTools\Logs`；测试构建（`cfg(test)`）或库测试只回退至 `<state_dir>/logs-fallback/`。两处均不可用时只向 stderr 报告去敏类型及必要错误码，不终止业务；`init` 返回 `None` 或 `init_gui` 的 `Some` 仅表示已接入早期记录/队列，不代表已取得磁盘写入能力。

每个落点只创建和续写四个固定诊断文件，所有来源进程、重启和跨日共用同一组文件并继续追加，不生成日期、进程、分段或备份日志：

| 文件 | 只收级别 |
|---|---|
| `debug.log` | DEBUG（含逐次请求/返回的常规交互细节） |
| `info.log` | INFO（关键开始、成功结果、状态切换与结果摘要） |
| `warn.log` | WARN（可继续的异常、重试、退化或回退） |
| `error.log` | ERROR（导致当前操作失败的最终错误） |

没有事件的级别保留空文件；每条放行事件按实际级别只写一次，一行只进入一个文件，并发写入不交错破坏记录。每个文件最大 **20,971,520 字节（20 MiB，含 UTF-8 字节和末尾 LF）**，四文件在同一落点合计最高 80 MiB；以记录时间为准最长保留 14 天，持续追加不续期旧记录。恰好达到上限允许写入；将超限时须在写入前按整行淘汰该级别文件最旧的一批记录，保留最近记录和新事件，不短暂超限、不截断任何一行、不清空整份历史，也不挤占其他级别文件。

既有旧版诊断文件按原保留期自然淘汰，不再创建或续写：`jchtools.<UTC日期>.<pid>-<启动纳秒>-<序号>[.<分段>].log`、`jchtools.<UTC日期>.<数字pid>[.<分段>].log` 与 `jchtools.log.<UTC日期>`。不为迁移直接截断或删除已有超大旧日志；未知名称、归属无法确认的同名文件、压缩历史、`.bak` / `.backup`、目录、符号链接和其他非普通文件不作为可覆盖的日志，不会被当作新四文件续写、覆盖或递归清除，也不会把性能日志或他人的日志算作可删除历史。

同一落点的跨进程互斥串行化四文件的容量检查、过期清理、淘汰与整批写入；写前在互斥区内重新获取目标文件及大小，不依赖进程缓存长度。锁文件不是日志，不包含业务数据。独立入口等待锁；GUI 后台 writer 有界等待，避免启动时阻塞。写入失败只经去敏 stderr 报告一次，不向失败 sink 递归写日志。

容量、保留与写入顺序：

1. 持锁按事件实际级别选择目标文件（`debug.log` / `info.log` / `warn.log` / `error.log`），写入前取得整批实际字节数，批次不拆开单个事件。
2. 恰好达到 20 MiB 可直接写入；将超限时先在该文件内按记录时间从旧到新淘汰最旧完整行腾出空间，保留最近记录与本次新事件；不截断中文行、不清空整份历史、不动其他级别文件。
3. 启动及运行期间检查全部四文件的过期记录，按记录时间清理超过 14 天的内容（追加不续期）；淘汰与清理在同一落点以独占暂存重写并原子替换完成，暂存不是日志、完成后清理，失败保留原件并走既有失败退化，不递归记错。
4. 在锁内整批追加写入；并发进程间不交错破坏记录，单条事件只出现于其级别文件一次。
5. 旧版分段文件不再续写，按原保留期自然清理；归属未确认的文件、链接与既有超大旧文件不作为可覆盖日志，处理失败不绕过上限改用截断或覆盖。

单条记录最大 **65,536 字节**（含 LF）。整行超限时 `summarize_record` 按完整引号/转义字段解析，仍保留行首 `时间 [服务名] [级别]` 前缀、`thread_id`/`component`/`event`、首个可用 `operation_id`/`request_id` 与行尾 `run_id`，并优先保留 span 链之后的最后一个事件级 `stage`/`error_type`/`error_code`/`elapsed_ms`，避免外层同名字段遮蔽真实失败；丢弃大块上下文并附 `truncated=true original_bytes=<原始UTF-8字节数>`，不截断 UTF-8 或引号字段。原有文本摘要上限仍为 2,048 字节。

队列过载时在 stderr 输出 `event=diagnostic_queue_dropped error_type=QueueFull` 并在下一次可写事件中记录告警；DEBUG 不主动采样，但不可写文件、队列过载或异常退出不构成无条件落盘保证。主动退出使用 `Guard` / `hold_for_process` / `flush_before_exit` / `FlushOnDrop`，不承诺所有压力下的无限等待。

### 运行读取方法

- 排障默认合读四份文件，不要只看单个级别下结论：`debug.log` 含逐次请求、返回与常规细节，`info.log` 是关键起止与结果，`warn.log` / `error.log` 给出重试、回退与最终失败；空文件表示该级别无事件，不是缺失。
- 按行首 UTC 时间合并排序还原时序；用行尾 `run_id` 区分启动实例（同角色多实例、重启与 PID 复用不靠 PID 区分），用 `operation_id` / `request_id` / `attempt` 串联同一操作、请求与重试，`component` / `event` 定位阶段。跨进程交接用操作及请求关联，不把不同进程的 `run_id` 当成同一实例。记录级别以所在文件与行首 `[级别]` 一致为准。
- 各文件按自身容量独立淘汰最旧完整行，保留时间窗可能不同且高频 `debug.log` 的旧行可能更早消失，缺失早期 DEBUG 不等于未发生；显式设置 `JCH_LOG_LEVEL` 阈值过滤掉的低级事件也不会出现，复盘默认行为应以默认配置的合读结果为准。
- 旧版按日期/PID 分段文件是历史格式（`timestamp=` / `level=` / `pid=` 公共头），仅回溯既有库存时按旧格式读取；新事件只写四文件，不再生成旧格式。

### 4.1 性能数据启动隔离

`perf-tracing` 默认关闭，未启用时性能宏不生成代码，常开诊断仍可运行。启用时性能层与诊断层共用 tracing registry，但只放行 `perf` target，固定过滤 `perf=info`，不读环境变量。

- 本程序性能文件写入 `<state_dir>/perf-logs/<PID>-<启动纳秒>-<序号>/jchtools-perf.log.<UTC日期>`，按日轮转、不写控制台。`perf::appender` 以 `create_dir` 排他预留启动目录，同日重启换目录，不追加上次数据；读取端只访问当前启动目录。独立 `perf::init` 与组合 `logging::init` 共用同一构造规则。性能文件继续按真实进程启动独占目录与文件，不随诊断日志改为四文件共用。
- 共享代理每次启动或替换引擎都为该次 spawn 预留 `perf-logs/xberg/<唯一启动标识>/`，通过 `XBERG_PERF_LOG_DIR` 交给引擎，不复用上次落点。目录不能独占创建时关闭本次性能采集，不阻碍业务，也不回退到共享性能文件。
- span 关闭事件带 `time.busy`（enter 区间总墙钟，不是 CPU 时间）和 `time.idle`（两次 enter 间的等待），任务结束事件带安全工作量计数；span 名称与字段是跨版本比较口径。性能目录、文件或 subscriber 初始化失败时安静退化，不影响业务；Guard 须活到进程退出前才能刷盘。

## 5. 进程生命周期

- **主界面**：`apps/desktop/main.rs` 进入 `crates/gui/src/gui.rs` 的 `run_with_startup`，在窗口创建前调用 `logging::init_gui(...)`，以有界内存队列（1,024 行）接收已格式化事件并安装 panic hook；首屏回调在 `crates/gui/src/gui/run.rs` 调用 `GuiGuard::start` 后，后台 writer 才定位普通或隔离状态目录、等待有界锁并按队列顺序续写。启用 `perf-tracing` 时首屏前事件与 span 耗时同样先入队，独占性能目录由后台建立；窗口创建失败或快速关闭时 `GuiGuard` 析构也会启动并刷盘。安装器通过主程序内部 `--maintenance-stop` 发起交接时，以「工具箱安装维护」（`desktop-maintenance`）身份记录，不归为主窗口。
- **统一后台**：`apps/background/src/main.rs` 的 Cargo 目标 `jchtools-background` 随包以 `JchTools.Background.exe` 交付。区分「工具箱后台」（`background`）、「工具箱临时后台」（`background-temporary`）、内部「工具箱后台维护」（`background-maintenance`，`--maintenance-autostart`）及「Xberg 代理」（`xberg-broker`）；旧 `snap-ocr-worker.exe` 只在安装迁移及历史中识别。启动服务前解析主状态目录并接入诊断，不可用时仍尝试用户级备用目录。安全退出检查、进程组保护初始化和服务启动失败分别记录；`--capabilities` 不初始化日志。
- **jchocr**：`apps/jchocr/src/bin/jchocr.rs` 是独立命令入口。识别、参数拒绝和标准输出错误写入默认诊断文件。正常输出帮助或版本不创建日志；日志不回显原始参数、图片数据、识别结果或用户图片路径。
- **点击立即安装后未见向导**：按点击时间和版本查后台窗口操作和 `update_install_requested`，再按操作标识追踪更新锁、安装包重验与 `update_installer_spawn_requested`。`update_installer_launched` 仅代表创建了进程，不证明向导已出现；需核对窗口确认结果和 `installer-<操作标识>.log`，把提前退出、启动失败与用户取消分开判断。
- **安装排障**：在当前用户的 `%LOCALAPPDATA%\JchTools\logs` 下按 `installer-*.log` 核对向导启动、实际临时目录、安装目标和终态，关联同名的 `.inno.log` 查看文件部署与入口登记。外层向导在私有桌面运行固定版本 Inno 静默安装，只把明确的磁盘空间不足对话框、空间查询或写入耗尽记录为磁盘不足并写入 `disk_full` 回执；权限拒绝、占用、清单不符或其他检查失败只记 `closed`/`isolated` 等事实，不另设错误码。应用日志记录所属后台的收尾、自动结束、原位覆盖或整套换位和命令补齐。安装器只在磁盘空间不足时返回 112，其余均返回 0，不能据此判断升级成功。应用内更新按本次标识读取安装回执，只有已核实生效版本的完成记录才代表已更新；取消、关闭和回执缺失不能当作成功。主程序不在启动阶段因安装状态弹错，`jchocr` 也不返回安装专用错误码；后台在安装未完成或旧后台尚未退出时只记录状态并静默跳过。卸载仍按空闲交接处理，参照卸载日志。真实安装、升级及卸载效果需另行核验。
- **升级关闭旧主窗口**：按同一安装尝试标识查 `maintenance_foreground_close_requested`、关闭请求回执或拒绝、`maintenance_install_terminate` 与最终的 `maintenance_install_exit_confirmed` 或 `maintenance_install_switch_required`。请求回执不等于旧进程已退出；换位时核对安装器的新实例启动决定。
- 启动事件 `application_started` 记录 application、role、version、实际日志落点（`logs/` 下四分级文件的目录）、级别及 `mode`/`debug_assertions`；`mode` 描述实际 debug assertions 配置，不是 Cargo profile。主目录不可用回退时记录 `diagnostic_directory_fallback`，建档清理成功时记录 `diagnostic_retention_completed`。正常停止写 `application_stopping` / `application_stopped`，panic 写 `application_panicked`。
- 真实用户旧日志库存不自动迁移或截断；旧版分段按原保留期自然清理，归属未确认或异常超大的既有文件不作为可覆盖的新日志。若新四文件落点本身不可写，按上述回退与 stderr 去敏报告策略退化，不终止业务。
