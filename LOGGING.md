# JchTools 诊断日志约定

本文件说明 JchTools 第一方 Rust 进程共用的诊断日志与性能日志隔离约定、API 和运维用法。权威需求是 [P-10](openspec/specs/application-contract/spec.md)；实现和测试分别见 `crates/foundation/src/logging*`、`crates/foundation/src/perf.rs`。

## 1. 范围与边界

- 适用于主包及 `crates/`、`optional/snap-ocr-worker/` 中接入 `jchtools-foundation` 的 GUI、后台服务、共享代理、截图 worker 与 `jchocr`。不适用于 `vendor/`、生成物、测试夹具、`scripts/`，以及独立的性能日志目录和 GUI 内存运行日志（S-07/U-10）。
- 主程序与 worker 共用同一日志基础设施，不另建日志框架或 sink；日志只观察现有业务结果，不为补日志改变返回结果、重试次数、超时、协议或取消语义。
- 诊断日志用于运行期问题定位，不是报告导出。系统压力记录 CSV、定时任务执行日志导出与 GUI 运行日志分别属于对应功能。

## 外部交互验收

**强制要求，适用于全部现有和新增对接。** 本节规定验收标准，代码覆盖和自动检查尚未逐项验证。默认级别的本地 `.log` 应能回答谁在何时、以什么配置、对哪个目标做了什么，实际收到什么，哪一步为何失败，之后怎样处理，最终是否成功。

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

### 如何判定通过

1. 在隔离环境使用默认日志级别，覆盖成功和可模拟的失败，以及适用的重试、回退、取消、并发和跨进程情况。为每个对接点记录验收范围与未验证项。
2. 只交给验收者该轮本地诊断日志。验收者应能按关联字段还原请求、返回、首次异常、处理决定及最终结果。不得依赖截图、界面提示、抓包、源码、对端日志或开启 DEBUG 重跑。
3. 核对真实身份、配置和目标是否保留，测试密码、令牌、授权码及正文是否完全未出现。遗漏请求或结果、错误串到另一请求、泄露秘密或只见笼统失败提示均不通过。

例如，W3 登录跳转失败时，应能区分缺少 Location、来源或路径不允许、跳转超限和落点不符。代理问题应能区分未配置、环境变量覆盖、命中绕过规则和代理拒绝连接。注册表写入成功后子进程仍用旧值，应能确认进程继承了哪份配置，以及是否观察到新值生效。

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
tracing::info!(
    component = "existing_component",
    event = "existing_operation_started",
    operation_id = %logging::new_operation_id(),
    "操作开始"
);
// 保留原有业务语句；仅在现有成功或失败分支记录真实结果。
tracing::info!(
    component = "existing_component",
    event = "existing_operation_completed",
    elapsed_ms = logging::elapsed_ms(started),
    count = 2_u64,
    "操作完成"
);
```

已有 `std::io::Error` 的失败分支记录错误分类、原生码和耗时：

```rust
// error: &std::io::Error；started: Instant，均来自现有插入点。
tracing::error!(
    component = "existing_component",
    event = "existing_operation_failed",
    stage = "existing_stage",
    error_type = ?error.kind(),
    error_code = error.raw_os_error(),
    elapsed_ms = logging::elapsed_ms(started),
    "操作失败"
);
```

- 复用目标已有组件参数、事件族和真实统计；不虚构结果或为普通 helper、纯透传层堆叠重复事件。
- `ERROR` 记录导致当前操作失败的最终错误；`WARN` 记录可继续的异常、重试、退化或回退；`INFO` 记录关键开始、成功结果和状态切换；`DEBUG` 记录常规细节。正常取消及预期内的可选能力缺失保持原级别，不因捕获到错误自动升级。
- `%` / `?` 会按文本处理，但调用方仍不得传入协议、模型、OCR、终端或文件正文。只有已知不含敏感正文的诊断文本才使用 `error = %logging::safe_error(...)`。
- panic hook 只记录 `payload_kind` 与源码位置等元数据并调用原 hook，不写 panic payload 或堆栈。普通事件不自动采集堆栈；不得为补日志新增 backtrace 捕获或改变错误传播。

## 3. 配置、格式与去敏

- `JCH_LOG_LEVEL` 去除首尾空白后按大小写无关的 `debug` / `info` / `warning` / `error` 选择阈值；未设置、非 Unicode、空或非法值均为 INFO；`warn` 与 `trace` 不是支持值。DEBUG 放行 DEBUG/INFO/WARN/ERROR 且不采样（不含 TRACE），INFO/WARN/ERROR 按阈值抑制低级事件。
- 放行目标：`jchtools` 与 `snap_ocr_worker` 按前缀匹配（`starts_with`），`JchTools` 与 `jchocr` 按精确匹配或 `::` 子模块边界匹配；其他第三方 target 不放行。`RUST_LOG` 不接管诊断配置，性能层不读 `RUST_LOG`。阈值只过滤事件，INFO 操作 span 仍保留用于关联。
- 每条事件一行：`timestamp=<UTC RFC3339 微秒> level=<级别> pid=<pid> thread_id=<线程> component=<组件> event=<事件名>`，随后是 span 链（`span_id`、`span` 及字段）和结构化字段。没有显式 `component` 时头部回退 metadata target。
- 文本字段经去敏、有界（2,048 字节）并转义引号、反斜杠和控制字符；数值/布尔字段保持结构化。字段名命中密码、令牌、授权头、Cookie、session、credential 等敏感名时替换为 `[redacted]`。
- 不记录请求/响应/配置对象、无限 stdout/stderr、截图、OCR/提示/文件正文、认证头、密码/令牌/Cookie/私钥。除 ID、类型、长度、数量、状态、耗时和截断标记外，按 P-10 记录实际身份、目标、配置及非秘密请求和返回字段。URL 用 `safe_url` 后仍须剔除路径中携带的秘密。

## 4. 文件、容量与保留

主落点为 `<state_dir>/logs/`。主目录不可用时，生产回退到当前用户 LocalAppData 下的 `JchTools/Logs`；`test-hooks` 或库测试只回退至 `<state_dir>/logs-fallback/`。两处均不可用时只向 stderr 报告去敏类型及必要错误码，不终止业务；`init` 返回 `None` 或 `init_gui` 的 `Some` 仅表示已接入早期记录/队列，不代表已取得磁盘写入能力。

每个落点的每个自有诊断文件最大 **1,048,576 字节**（含 UTF-8 字节、字段分隔和末尾 LF），自有诊断文件总数最多 **10 个**（含活动文件与全部确认归属的历史），14 天为最长修改保留期；容量或数量优先时可提前淘汰近期历史。

| 确认归属的名字 | 说明 |
|---|---|
| `jchtools.<UTC日期>.<pid>-<启动纳秒>-<序号>.log` | 当前进程的零分段；启动标识缓存一次，PID 复用也不接续旧文件 |
| `jchtools.<UTC日期>.<pid>-<启动纳秒>-<序号>.<分段>.log` | 同一次启动的按日/大小分段，以 `create_new` 排他创建 |
| `jchtools.<UTC日期>.<数字pid>[.<分段>].log` | 既有历史格式，仅纳入计数与保留期处理，不再创建或续写 |
| `jchtools.log.<UTC日期>` | 既有旧格式，仅纳入计数与保留期处理，不创建、不重命名 |

未知名称、压缩历史、`.bak` / `.backup`、目录、符号链接和其他非普通文件全部排除，不递归遍历；不会把性能日志或他人的日志算作可删除历史。

参与进程在同一落点旁的锁文件（`logs.retention.lock`，回退为 `Logs.retention.lock` / `logs-fallback.retention.lock`）通过 `std::fs::File::lock` 串行化容量检查、创建、保留和写入；锁文件不是日志，不包含业务数据。独立入口等待锁；GUI 后台 writer 有界等待，避免启动时阻塞。`ObservedWriter` 使用 65,536 字节 `BufWriter` 按完整事件批次批量提交非阻塞队列；写入失败只经去敏 stderr 报告一次，不向失败 sink 递归写日志。

保留与分段顺序：

1. 持锁按当前 UTC 日期与缓存的进程启动标识选择零分段；写入前取得整批实际字节数，批次不拆开事件。
2. 当前分段容不下整批，或尚未持有 writer 时目标普通文件已存在，则递增分段号；不重命名、覆盖、截断或追加上一 writer 的文件，不把单条记录写到两个文件。
3. 排他创建前由 `retain_owned` 枚举精确归属的普通文件，先检查所有候选容量和修改时间，再按修改时间升序、完整路径升序稳定排序。既有超大自有文件会在任何删除前使初始化/写入失败并走原有回退策略，不删除或截断它来冒充满足限容。
4. 按同一顺序删除超期文件，以及为尚未创建的新分段预留名额后仍超过 10 个的最旧文件；删除失败则本次日志操作失败，不绕过上限继续创建或写入。
5. 用 `create_new` 返回的独占句柄在锁内写入完整批次；其他进程淘汰曾属本进程的旧分段时，本进程下一批次发现路径消失后丢弃旧句柄并重新排他创建。
6. 初始化在同一次持锁中完成新分段的保留检查与建档；后续按日期或容量分段沿用相同策略。

单条记录最大 **65,536 字节**（含 LF）。整行超限时 `summarize_record` 按完整引号/转义字段解析，保留头部 `timestamp`/`level`/`pid`/`thread_id`/`component`/`event`、首个可用 `operation_id`/`request_id`，并优先保留 span 链之后的最后一个事件级 `stage`/`error_type`/`error_code`/`elapsed_ms`，避免外层同名字段遮蔽真实失败；丢弃大块上下文并附 `truncated=true original_bytes=<原始UTF-8字节数>`，不截断 UTF-8 或引号字段。原有文本摘要上限仍为 2,048 字节。

队列过载时在 stderr 输出 `event=diagnostic_queue_dropped error_type=QueueFull` 并在下一次可写事件中记录告警；DEBUG 不主动采样，但不可写文件、队列过载或异常退出不构成无条件落盘保证。主动退出使用 `Guard` / `hold_for_process` / `flush_before_exit` / `FlushOnDrop`，不承诺所有压力下的无限等待。

### 4.1 性能数据启动隔离

`perf-tracing` 默认关闭，未启用时性能宏不生成代码，常开诊断仍可运行。启用时性能层与诊断层共用 tracing registry，但只放行 `perf` target，固定过滤 `perf=info`，不读环境变量。

- 本程序性能文件写入 `<state_dir>/perf-logs/<PID>-<启动纳秒>-<序号>/jchtools-perf.log.<UTC日期>`，按日轮转、不写控制台。`perf::appender` 以 `create_dir` 排他预留启动目录，同日重启换目录，不追加上次数据；读取端只访问当前启动目录。独立 `perf::init` 与组合 `logging::init` 共用同一构造规则。
- 共享代理每次启动或替换引擎都为该次 spawn 预留 `perf-logs/xberg/<唯一启动标识>/`，通过 `XBERG_PERF_LOG_DIR` 交给引擎，不复用上次落点。目录不能独占创建时关闭本次性能采集，不阻碍业务，也不回退到共享性能文件。
- span 关闭事件带 `time.busy`（enter 区间总墙钟，不是 CPU 时间）和 `time.idle`（两次 enter 间的等待），任务结束事件带安全工作量计数；span 名称与字段是跨版本比较口径。性能目录、文件或 subscriber 初始化失败时安静退化，不影响业务；Guard 须活到进程退出前才能刷盘。

## 5. 进程生命周期

- **GUI**：`crates/gui/src/gui.rs` 的 `run_with_startup` 在窗口创建前调用 `logging::init_gui(...)`，以有界内存队列（1,024 行）接收已格式化事件并安装 panic hook；首屏回调在 `crates/gui/src/gui/run.rs` 调用 `GuiGuard::start` 后，后台 writer 才定位普通或隔离状态目录、等待有界锁并按队列顺序续写。启用 `perf-tracing` 时首屏前事件与 span 耗时同样先入队，独占性能目录由后台建立；窗口创建失败或快速关闭时 `GuiGuard` 析构也会启动并刷盘。
- **主程序后台**：`src/main.rs` 的 `run_background` 用于 `--meeting-booking-service`、`--scheduled-tasks-service`、`--codeagent-service`、`--system-pressure-service` 与 `--xberg-broker` 等内部模式：解析状态目录、`logging::init`、`hold_for_process`、`FlushOnDrop`，服务失败记录 `application_failed` 后统一刷盘并按退出码 1 结束。
- **截图 worker**：`optional/snap-ocr-worker/src/main.rs` 的 `--xberg-broker`、`--service`、`--service--autostart` 分支沿用 `logging::init` / `hold_for_process` / `FlushOnDrop` / `flush_before_exit`；`--capabilities` 不初始化日志。
- **jchocr**：`crates/jchocr/src/bin/jchocr.rs` 的 `--xberg-broker` 分支与 `crates/jchocr/src/jchocr.rs` 的识别路径初始化并刷盘；帮助、版本和参数解析错误在日志初始化之前返回。
- 启动事件 `application_started` 记录 application、role、version、实际日志文件、级别及 `mode`/`debug_assertions`；`mode` 描述实际 debug assertions 配置，不是 Cargo profile。主目录不可用回退时记录 `diagnostic_directory_fallback`，建档清理成功时记录 `diagnostic_retention_completed`。正常停止写 `application_stopping` / `application_stopped`，panic 写 `application_panicked`。
- 真实用户日志库存不自动扫描、清理或迁移；若落点包含超大自有历史，会按上述失败策略退化，需另行授权处理该库存。
