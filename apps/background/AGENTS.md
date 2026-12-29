# AGENTS.md · jchtools-background（统一后台）

本文件说明 `apps/background/` 的入口与截图功能约定。全局开发纪律见仓库根 [AGENTS.md](../../AGENTS.md)。统一后台与诊断日志见[全局约束](../../openspec/specs/application-contract/spec.md)（P-18、P-10），截图交互、结果窗与隐私见[截图 OCR](../../openspec/specs/screenshot-ocr/spec.md)，推理与引擎生命周期见[共享引擎](../../openspec/specs/shared-inference/spec.md)。

## 职责

统一后台随主包交付为 `JchTools.Background.exe`，负责本安装在当前用户会话中的托盘、更新、后台任务和共享 Xberg 引擎管理。关闭主窗口不退出常驻后台。截图 OCR 是其中一项功能，不另起专用服务。下表列出截图相关模块。

| 模块 | 职责 |
|---|---|
| `src/service.rs` | 服务主体：单实例、模型生命周期/重载、settings.json、注册表开机自启、错误分类（O-30） |
| `src/service/protocol.rs` | 当前用户会话专属命名管道，只传状态/控制消息，不传截图或文字 |
| `src/service/tray.rs` | 原生 Win32 消息循环：托盘图标、全局热键、冻结框选窗（独立于 Slint） |
| `src/capture_win.rs` | 鼠标所在显示器物理像素 GDI 截图；内存 BGR→PNG，不落盘（O-29） |
| `src/result_window.rs` | Slint 结果窗/设置窗（`ui/result.slint`，O-21/O-22） |
| `src/shared_xberg.rs` | `SharedXbergClient` 经共享运行时发起截图识别和模型状态查询，定义 `ClientError` 和 `SnapshotState` |

## 入口与命令

本包不是工作区默认成员。从仓库根目录运行全包离线单元测试 `python scripts/ut.py`，独立静态检查用 `python scripts/static_check.py`。单独构建和检查本包：

```powershell
cargo build --manifest-path apps/background/Cargo.toml --bin jchtools-background
cargo clippy --manifest-path apps/background/Cargo.toml --lib --bin jchtools-background -- -D warnings
```

- 用户从秒启工具箱主界面使用后台功能，不直接运行后台程序。`src/main.rs` 无参启动返回退出码 2。内部入口包括 `--service`（常驻）、`--service--autostart`（登录自启）、`--service--xberg`（无托盘临时推理）、`--xberg-broker`（引擎代理）、`--maintenance-autostart`（自启维护）和 `--capabilities`（版本握手）。
- 本包测试全部为离线隔离单元测试（`python scripts/ut.py` 口径）：只用内存、临时文件与通道状态机，不启动子进程、不建真实窗口/管道/剪贴板、不读写注册表、不访问网络或真实账户，外部依赖以替身替代（托盘测试句柄、Slint 测试后端、假时钟与注入值）。真实 GDI 捕获、托盘消息循环、全局热键注册、真实剪贴板发布、多 DPI 与模型常驻行为不在 UT 覆盖内，仍如实标注未验证。

## 与主包的耦合边界（改动须双端同步）

- 真实 crate 级共享：本服务依赖 workspace 的 `jchtools-foundation` 与 `jchtools-xberg`，主程序与 jchocr 使用同一组基础/推理实现。日志与设置在 `crates/foundation/src/{logging,xberg_settings}.rs`，runtime 在 `crates/xberg/src/{xberg_runtime,xberg_runtime_windows}.rs`；worker 的 `src/lib.rs` 不再通过 `#[path]` 重复编译主包源文件。本包已无 `test-hooks` 特性：测试隔离一律 `cfg(test)`，生产与测试共用同一产品代码路径。
- `crates/foundation/src/app_identity.rs` 定义交付文件名 `BACKGROUND_EXE`，`crates/assets/src/snap_ocr_assets/manifest.rs` 据此核对安装路径。`crates/assets/build.rs` 嵌入根 `resources/snap-ocr-assets.json` 或 `JCHTOOLS_SNAP_OCR_MANIFEST` 指定的清单；打包时按实际后台程序回填 worker 条目的 size/sha256，后台程序本体不嵌入主 EXE。
- `crates/gui/src/gui/background.rs` 以 `--service` 启动常驻后台。两端共用 `crates/assets/src/snap_ocr_assets/readiness.rs` 的 `pipe_name`，服务端见 `src/service/protocol.rs`。修改 `--capabilities` 版本握手、管道命令或热键映射时同步核对前后台；`scripts/static_check.py` 的 `snap_pipe_command_sync` 检查 `crates/gui/src/gui/snap_ocr.rs` 的命令与服务端分发表。
- 产品改名/交付同步清单见根 AGENTS.md 第 5 节，不在此重复。

## 本地约定与陷阱

- 仅 Windows（`cfg(windows)` 贯穿服务、截图与托盘）；Slint 锁 `=1.19.1`，与主程序同版本。
- 界面与错误文案中文；错误按 O-30 分类并去敏。截图的隐私边界唯一见 O-29；实现使用内存图像经 base64 传共享引擎，Xberg 子进程 stderr 丢弃，不进日志。
- 识别经共享 Xberg 运行时代理（XB-14 唯一共享进程，不再直连子进程）；取消、超时与进程退出的语义边界见根仓 `crates/xberg/src/xberg_runtime.rs` 与 XB 分区需求，服务侧按 `ClientError` 分类处置并触发重载，不自动重试（XB-08）。
- 测试环境变量：bin 启动时只要存在 `JCHTOOLS_TEST_STATE_DIR` 或 `JCHTOOLS_SNAP_OCR_TEST_ASSET_ROOT` 即以退出码 64 拒绝启动，不回退到真实配置（防隔离驱动误启错版本）；库测试中仅 `settings::root` 与测试自启子键派生在 `cfg(test)` 下读取后者作隔离覆盖，UT 不写真实用户状态。管道及单实例身份复用 foundation 从当前主 Token 取得的用户 SID 与 SessionId；读取失败返回错误，不回退继承的 `USERNAME` / `USERPROFILE`。
- 日志通过 `jchtools-foundation` 共用 `crates/foundation/src/logging.rs`，记录与保留边界唯一见合同 P-10；修改共享模块时须同时核对主程序、jchocr 和服务调用。
- lint 硬门禁在本 crate `[lints]` 独立声明：`warnings`、clippy pedantic 及 `unwrap_used` / `expect_used` / `dbg_macro` / `todo` / `unimplemented` 全 deny，编辑须维持零告警；`perf-tracing` 为本 crate 可选特性（转发 foundation），默认关闭。foundation 在自己的 crate 内处理日志/性能特性，worker 不再维护源码复编需要的 `unexpected_cfgs` check-cfg 例外。
- 源码注释中的任务编号（O-xx / XB-xx / P-xx）用于定位对应已批准需求，改动前按编号查对应需求文档，不把实现注释当成规格本体。
