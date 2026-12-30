# JchTools 诊断日志指南

本文用于排查第一方 Rust 进程的运行问题。记录范围、分级、保密、容量和保留规则以 [P-10](openspec/specs/application-contract/spec.md#requirement-p-10) 为准。界面运行日志、压力记录 CSV、定时任务导出和发布记录不是诊断日志。

## 从哪里查

1. 打开当前用户状态目录下的 `logs/`，不是安装目录。主目录不可用时查 `%LOCALAPPDATA%\JchTools\Logs`；测试仅回退到 `<state_dir>/logs-fallback/`。两处都不可写时查 stderr 的去敏错误。
2. 合读 `debug.log`、`info.log`、`warn.log`、`error.log`，按行首 UTC 时间排序。先从 `info.log` 找操作，再查逐次交互、重试和最终失败。各文件独立淘汰，早期 DEBUG 缺失不代表请求未发生。
3. 从 `application_started` 确认版本、实际角色、目录和级别。`mode` 表示 `debug_assertions`，不是 Cargo profile。用行尾 `run_id` 区分同一角色的不同启动实例，不依赖 PID。
4. 按 `operation_id` 追踪跨进程操作，用 `request_id` 区分请求、`attempt` 区分尝试，再看 `component`、`event` 和 `stage`。跨进程时不要要求 `run_id` 相同。

日志含真实身份、内网地址和路径，仅供本机排障。验收报告只留定位信息，不附整份日志。

### 日志不全时

- 查 `diagnostic_directory_fallback`（切换目录）、`diagnostic_retention_completed`（清理完成）及 `diagnostic_queue_dropped`（队列已满）。队列丢弃先报 stderr，恢复可写后再记告警。异常退出不保证刷盘。
- 检查 `JCH_LOG_LEVEL`：去除首尾空白、忽略大小写，接受 `debug`、`info`、`warning`、`error`。未设置或无效时用 DEBUG，`warn` 和 `trace` 均无效。`RUST_LOG` 不控制诊断。阈值过滤事件，不移除关联用的 INFO span。
- 旧版日期或 PID 分段只供历史回溯，按 `timestamp=`、`level=`、`pid=` 读取。新记录不再写入这些文件。

## 进程与安装排障

| 现象 | 查什么 |
|---|---|
| 主窗口或后台中断 | 对照 `application_stopping`、`application_stopped`、`application_panicked` 和最后一个业务阶段。panic 仅有类型与源码位置等元数据。 |
| 找不到独立截图进程 | 截图在统一后台中，按组件查。区分 `background`、临时后台 `background-temporary` 和代理 `xberg-broker`。维护操作查 `desktop-maintenance` 或 `background-maintenance`。 |
| 命令没有日志 | `jchocr` 正常显示帮助或版本、后台执行 `--capabilities` 时不初始化日志。识别、参数拒绝和输出失败查四份诊断文件。 |
| 点击「立即安装」未见向导 | 按时间和版本找 `update_install_requested`，再查更新锁、安装包重验和 `update_installer_spawn_requested`。`update_installer_launched` 只证明进程已创建，继续查窗口确认和安装日志。 |
| 旧窗口未退出 | 按安装尝试标识查 `maintenance_foreground_close_requested`、请求回执、`maintenance_install_terminate`，最终看 `maintenance_install_exit_confirmed` 或 `maintenance_install_switch_required`。收到请求不等于已退出。 |

安装日志位于 `%LOCALAPPDATA%\JchTools\logs`。用 `installer-<操作标识>.log` 查向导、临时目录、目标与终态，配对 `.inno.log` 查文件部署和入口登记。退出码 `112` 表示磁盘空间不足；`0` 不能证明成功。核对本次回执与实际生效版本，区分取消、关闭、回执缺失和安装完成。卸载另查卸载日志。

## 接入共享日志

统一使用 `jchtools_foundation::logging` 和 `tracing`，不另建写入通道。复用现有组件和稳定的 `snake_case` 事件名，在真实业务分支记录结果，不为日志改变重试、超时、协议、取消或错误传播。

| 场景 | 接口与注意事项 |
|---|---|
| 服务、代理、CLI | 业务开始前调用 `init(state_dir)`，持有 `Guard` 或交给 `hold_for_process`。主动退出用 `flush_before_exit` 或 `FlushOnDrop`。 |
| GUI | 创建窗口前 `init_gui(override_dir)` 接入 1,024 行队列，首屏后 `GuiGuard::start` 异步打开文件。提前退出由析构启动并刷盘。取得 `GuiGuard` 不代表磁盘可写。 |
| 操作与耗时 | 用 `operation_span` 新建上下文，或用 `operation_span_with_id` 继承已有标识。按需用 `new_operation_id`、异步 `Instrument` 和 `elapsed_ms`。 |
| 错误与 URL | `std::io::Error` 记录 `kind()` 和 `raw_os_error()`。`safe_url` 去掉用户信息、查询和片段，路径中的秘密仍须剔除。`safe_error` 只处理已知安全的诊断文本，不能用来过滤业务正文。 |

- `tracing` target 接受 `jchtools` 前缀，以及 `JchTools`、`jchocr` 本身和它们的 `::` 子模块。缺少 `component` 时使用 target。
- `%`、`?` 不保证内容安全。禁止转储对象或命令输出。`jchocr` 不记原始参数、用户图片路径、图片或识别结果。panic hook 只记元数据并调用原 hook，不采集正文或堆栈。
- 文本字段上限 2,048 字节，单行含 LF 上限 65,536 字节。发现 `truncated=true` 时查 `original_bytes`；摘要优先保留关联标识及事件自身的 `stage`、`error_type`、`error_code`、`elapsed_ms`，不要误读外层 span 的同名字段。
- 维护写入逻辑时，在同一落点的跨进程锁内重新核对文件与大小、清理并整批追加。清理用独占暂存和原子替换，失败保留原件。独立入口等锁，GUI 写线程有界等待；写入失败只向 stderr 去敏报告一次，不递归记错。

## 外部交互核验标准

按 [P-10 外部对接](openspec/specs/application-contract/spec.md#scenario-p-10-所有外部对接的请求与返回)及其配置、代理和保密条款，逐个对接点记录覆盖与缺口。按[离线 UT 约定](AGENTS.md#离线单元测试p-12)用替身触发成功、可模拟失败及适用的超时、取消、重试、回退和并发，核对默认四份日志。请求与返回必须能配对，保留实际非秘密配置，不得出现测试秘密或正文。

重点区分容易混淆的结果：注册表写入与子进程实际继承、代理配置与实际选路、请求发出与对端确认、协议成功与业务成功。

## 异机部署排障标准

新增或修改启动、后台和用户操作路径时，包括纯本地操作，核验者只读本轮默认日志就应能回答：

1. 哪个版本、哪个实例执行了什么操作？采用了哪份配置，来源是什么？
2. 最后确认成功的步骤和首次可观测的失败在哪里？错误类型、原始错误码和原因是什么？
3. 后续如何处理？最终成功、失败还是未知？若无法确认，最后已知事实和缺失证据是什么？

如果本可记录的证据仍需登录部署机、查看界面、翻源码、查对端、抓包、调高日志级别、附加调试器或重新部署才能取得，则不满足标准。真实部署未实测须单列，不以 UT 代替。

## 性能日志

[性能采集](crates/foundation/src/perf.rs)由 `perf-tracing` 启用，默认关闭。与诊断共用 tracing registry，但固定过滤 `perf=info`，不读环境变量。只分析本次启动目录：

- 应用：`<state_dir>/perf-logs/<PID>-<启动纳秒>-<序号>/jchtools-perf.log.<UTC日期>`。
- Xberg：代理每次启动或替换引擎时独占创建 `perf-logs/xberg/<唯一启动标识>/`，通过 `XBERG_PERF_LOG_DIR` 传入。创建失败则关闭本次采集，不复用旧目录。

`time.busy` 是进入 span 期间累计的墙钟时间，不是 CPU 时间；`time.idle` 是两次进入之间的等待。跨版本比较沿用相同 span 名、字段和工作量口径。初始化失败不影响业务，Guard 保留至进程退出前。
