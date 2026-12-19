# 秒启工具箱

Windows x64 桌面工具箱，用来解压文件、整理目录、识别截图和转换文档。

**[下载最新版 · Windows x64 安装包](https://github.com/jchanghong023/JchTools/releases)**

运行安装包后，从开始菜单启动秒启工具箱。无需管理员权限。

新安装默认登录后静默驻留托盘，可在「设置」或托盘菜单关闭开机启动。升级保留原有选择。点主窗口 × 只关界面，后台继续运行。要关闭所有窗口并停止包括定时任务、会议预约、截图和自动检查在内的全部后台，请右键托盘图标选择「退出」。有任务时先确认，取消则继续运行。退出不改变下次登录的启动设置。

主界面按需打开、关闭后退出前台进程。后台只保留一个托盘，与截图、文档转换、转录共用的一个 Xberg 引擎分开；模型还在加载时也可以打开工具箱或截图复制。跨机剪贴板里的「最小化到托盘」仍会保留窗口和草稿，点击同一个工具箱托盘即可恢复。

每天 17:15 从 CNB 检查正式版，错过后在下次后台启动或唤醒 5 分钟后补查，每天最多自动检查一次。新版在后台下载并校验，收到 Windows 通知后点击「立即安装」才会升级。也可随时在「关于」查看进度、检查更新或安装已下载的版本。请先结束正在运行的任务。

应用更新、音频组件下载和 `jchocr` 下载网络图片时会读取当前 Windows 用户的手动代理及例外列表，HTTPS 使用系统信任链校验证书。切换代理后重新发起请求即可，无需设置 PowerShell 环境变量。若企业网关重新签发证书，需由公司 IT 将对应的根证书部署到 Windows 信任库。仅配置 PAC 或 WPAD 的环境不在支持范围内。

<a href="https://slint.dev/"><img src="https://raw.githubusercontent.com/slint-ui/slint/v1.19.1/logo/MadeWithSlint-logo-whitebg.png" alt="Made with Slint" width="128"></a>

## 功能

| 想做什么 | 怎么用 |
|---|---|
| 解压嵌套压缩包 | 用「递归解压」一次处理多层压缩包。 |
| 清理重复文件 | 用「目录整理」先分析，确认移动和删除清单后再执行。 |
| 截图识字 | 按 `Ctrl+Alt+O` 框选文字。命令行用 `jchocr --help`。 |
| 复制截图 | 按 `Ctrl+Alt+C` 框选，再按 `Ctrl+V` 粘贴。PNG 默认上限 1000 KB，可在「截图 OCR」修改。 |
| 整理文档 | 「转 Markdown」支持文档、图片和音视频；「MD 整理」可合并或拆分文件。 |
| 提交代码 | 「Git 工具」逐文件提交并推送，遇到冲突停止。需安装 Git for Windows。 |
| [跨机剪贴板](openspec/specs/cross-clipboard/spec.md) | 两端更新后填写同一可信私有 Git 仓库。粘贴文字、图片或文件，原件合计最多 1 MB，按 Ctrl+Enter 发送。超过 10 KB 的文字只显示摘要。所有启用接收的电脑（含发送端）每 5 秒检查一次，后台识图、转 Markdown 后将文字写入剪贴板，转换结果不截断。图片、文件原件和文件名不加密，专用分支 `jch-clipboard` 仅保留最新提交，服务器可能保留旧对象。 |

还可以设置定时任务、预约内网会议室、记录最近 20 分钟的系统压力，或使用 [CodeAgent 凭据维护和模型共享](docs/codeagent-sharing-background.md)。

[WeLink 黄区转发](openspec/specs/welink-forwarding/spec.md)：先在「设置」保存 WeLink 的 DB Key，再打开「开发 → WeLink 黄区转发」并点击「启动转发」。该功能仅使用已安装且获准的 GreeneTrans；不配置密钥不转发，保存也不会自动启动。关窗口不停止，点击「停止转发」才停止采集并保留未确认消息；下次手动启动会恢复这些待发项，不补发停机期间的新消息。「上传成功」表示 GreeneTrans 确认此包，不表示内网已收到。

工具箱不修改 GreeneTrans 的通道、代理或认证。若公司环境调整后托盘后台仍沿用旧环境，从托盘退出整个工具箱，再重新打开并手动启动转发；仅关窗口不会重启后台。

[红区粘贴板](openspec/specs/red-zone-clipboard/spec.md)：打开「开发 → 红区粘贴板」并点击「启动」后，用 Windows 原生 `Ctrl+C` 复制纯文字或一张图片。每 5 秒最多上传一次，期间只取最后一份，统一覆盖 `jchtools_red_clipboard_v1.zip`。页面显示最近 10 条上传记录（时间、类型、大小、结果与失败原因），不显示剪贴板内容。不支持文字与图片混合或复制文件；不用时请点击「停止」，关闭窗口不会停止。启动前已有的内容不上传，工具箱只确认本地上传，不处理红区接收。

「红区粘贴板」仅在受管设备明确允许沿用原 GreeneTrans 通道并覆盖上述固定文件时启用，工具箱不提供改通道的设置。若最近记录显示「未确认」，工具箱会暂停后续同名上传，避免迟到的旧请求覆盖新内容。

## 使用前请注意

- **先用副本试跑。** 解压成功后会永久删除源包和分卷。目录整理也可能永久删除文件，不进回收站，无法撤销。
- **关窗不等于停止后台。** 定时任务首次启动默认运行 `codeagent -p hello`，随后每 30 分钟一次，可能联网并消耗额度。不需要时可在「定时任务」中禁用或删除。
- 截图识别和文档转换可离线使用。音视频转录需另行下载组件；下载会验证服务器证书，并检查文件大小和摘要。CodeAgent 共享使用明文传输，仅在可信内网启用。

升级前请保存工作，升级后从开始菜单启动。若提示文件被占用，请重启后重试，不要跳过安装失败的文件。

<details>
<summary>开发与需求文档</summary>

## 从源码构建

安装 Rust 1.98.1 或更新版本（Windows x64 MSVC）、Visual Studio C++ Build Tools 和 Windows SDK。运行 `cargo run --bin JchTools`。生成安装包还需安装 Inno Setup 6（ISCC.exe）。构建前可用 `scripts/fetch-7zip.ps1` 获取解压引擎。

### 企业代理下的 HTTPS 下载

应用下载复用 [统一客户端](crates/foundation/src/download_http.rs)，每一跳重新匹配目标的系统代理例外。代理建立隧道时若返回 502、503、504，会在原超时内向同一代理再试一次。代理仍无法连接时，按现有策略直连一次。系统暂时查不到吊销信息时按平台尽力检查。未知签发者、证书过期、域名错误或已知吊销时停止，不会绕过校验。

Git 工具及跨机剪贴板优先保留 Git 和环境的显式配置，缺省时使用 Windows 手动代理。Git 的证书验证由 Git 自己执行，使用自带 CA 库的 Git 可能需要由管理员配置系统信任链。WeLink 和 CodeAgent 内网连接保持直连。详见 [联网开发与回归要求](AGENTS.md#41-联网代理与证书p-03p-09p-10)。

### CNB 安装包发布

在已登录 CNB 的 Windows 构建机上，一次只运行一个发布任务。`python scripts/publish-cnb.py` 覆盖调试快照，不通知客户端。`python scripts/publish-cnb.py --release` 按主程序完整版本号发布正式安装包，不能覆盖或回退；匿名回读大小和 SHA-256 一致后才更新正式索引。若安装包已上传但索引更新失败，可用 `--release --repair-index <本次原始安装包路径>` 核对原件后修复，不重传安装包。

联调必须另加 `--verify-group verify<8至32位小写十六进制编号>`，使用独立发布和下载地址，不将隔离构建分发给正式用户。首次获得应用内更新能力仍需手动安装一次。

### realtest 真实环境单元测试

在公司 Windows 电脑上用 Cargo 编译，直接调用产品代码，不用 Mock。不需要启动工具箱或另装验收程序。默认测试、`test-hooks` 与三级门不启用这套用例。不要在 CI 或全局环境变量中设置授权。

以网络图片为例，先只编译、列出测试，再经当次授权运行一项（PowerShell）：

```powershell
cargo test -p jchocr --lib --features realtest --no-run
cargo test -p jchocr --lib --features realtest realtest:: -- --list
$env:REALTEST_AUTHORIZE = 'image'
try {
    cargo test -p jchocr --lib --features realtest realtest::image -- --nocapture --test-threads=1
} finally {
    Remove-Item Env:REALTEST_AUTHORIZE
}
```

日常只需执行示例中从 `$env:` 开始的部分。保留 `-p`、`--lib` 和 `realtest::项目名`，只运行所选真实用例，不跑普通测试。换项目时同时替换包名、授权值和用例名。额外条件仅在核实后为本轮设置，用完移除。不要提供密码、令牌、DB Key、聊天内容或个人文件。

| 包 | 用例 | 真实影响及额外条件 |
|---|---|---|
| `jchocr` | `image` | 下载并解码 Slint 仓库公开 PNG，核对实际网络路径 |
| `jchtools-assets` | `update` | 查询 CNB，临时下载校验正式安装包，不安装 |
| `jchtools-markdown` | `component` | 读取 Xberg 收据，临时下载校验 GitHub 发行组件，不替换现有组件 |
| `jchtools-git-tools` | `git` | 在 `https://gitcode.com/jiangchanghong/cppcode.git` 创建或快进 `test` 分支，确认不触发自动化后设 `REALTEST_NO_AUTOMATION=1` |
| `jchtools-cross-clipboard` | `p2p` | 仅覆盖私有 `p2p` 的 `jch-clipboard`，回读但不改系统剪贴板。本机接收须已暂停。设 `REALTEST_P2P_URL` 为独立核准的完整 HTTPS 地址，确认没有自动化且已隔离接收端后设 `REALTEST_NO_AUTOMATION=1` 和 `REALTEST_P2P_ISOLATED=1` |
| `jchtools-codeagent` | `token` | 凭据变化时更新本人的 `JCH_CODEAGENT3_X_AUTH_TOKEN` |
| `jchtools-codeagent` | `model`、`sharing` | 每项一次真实推理，消耗额度；另获授权后设 `REALTEST_MODEL_AUTHORIZE` 为本项名。共享还需 `REALTEST_SHARING_ACCOUNT` 为本人账号；中心会记账，可能切换节点、刷新节点凭据 |
| `jchtools-welink-forwarding` | `database` | WeLink 已退出时只读核对库及群。`REALTEST_WELINK_ACCOUNT` 为账号目录名，`REALTEST_WELINK_GROUP` 为核准群数字 ID，`REALTEST_WELINK_DRIVER_SHA256` 为已核准驱动摘要 |
| `jchtools-welink-forwarding` | `green` | 通过企业获准的 GreeneTrans 通道上传一个随机名合成包 |
| `jchtools-red-zone-clipboard` | `red` | 仅上传并覆盖 `jchtools_red_clipboard_v1.zip`，不读取剪贴板；回执不明会保留防覆盖标记 |

只复制“可转发日志开始”和“可转发日志结束”之间的内容。`0 tests` 不代表通过。外部操作可能无法撤销；结果不明先核实，不自动重试。WeLink CLI 双群发送协议未核实，不提供发送用例；数据库检查不代表消息已发出。

## 需求与工程入口

已批准需求以 [OpenSpec](openspec/specs/) 为准：[全局约束](openspec/specs/application-contract/spec.md) · [文件整理](openspec/specs/directory-organization/spec.md) · [递归解压](openspec/specs/recursive-extraction/spec.md) · [MD 整理](openspec/specs/markdown-organization/spec.md) · [转 Markdown](openspec/specs/markdown-conversion/spec.md) · [截图 OCR](openspec/specs/screenshot-ocr/spec.md) · [共享引擎](openspec/specs/shared-inference/spec.md) · [Git](openspec/specs/git-file-publishing/spec.md) · [凭据维护](openspec/specs/codeagent-token-maintenance/spec.md) · [模型共享](openspec/specs/codeagent-model-sharing/spec.md) · [定时任务](openspec/specs/scheduled-tasks/spec.md) · [会议预约](openspec/specs/meeting-booking/spec.md) · [系统压力](openspec/specs/system-pressure-logging/spec.md) · [WeLink 黄区转发](openspec/specs/welink-forwarding/spec.md) · [红区粘贴板](openspec/specs/red-zone-clipboard/spec.md)

[CodeAgent 模型共享](docs/codeagent-sharing-background.md#中心模型目录与节点验证)由中心统一管理模型 ID 和默认项。普通电脑点击「测试连通性」即可同步目录；开启共享后自动用本机凭据逐项验证，只为通过的模型接单。自动验证消耗计入本机每日共享限额。

[构建与验证](AGENTS.md) · [桌面验收](e2e.md) · [诊断日志](LOGGING.md) · [第三方许可](THIRD_PARTY_NOTICES.md)

</details>
