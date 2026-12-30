# 秒启工具箱

Windows x64 桌面工具箱，用来解压文件、整理目录、识别截图和转换文档。

**[手动下载 · Windows x64 安装包（GitHub 可选渠道）](https://github.com/jchanghong023/JchTools/releases)**

无需管理员权限。安装完成后，完成页的「立即打开主窗口」只决定点击「完成」后是否打开主窗口，不控制后台启动。不勾选也可以稍后从开始菜单打开主窗口。后台已启动时，单击右下角的托盘图标，或右键选择「打开主界面」，也可以打开或恢复主窗口。

### 后台什么时候工作

| 入口 | 会做什么 |
|---|---|
| **登录 Windows** | 新安装默认只启动后台，不打开主窗口：提供托盘、截图热键、图片复制、模型预热和更新调度，有发布项时启动文件服务器，不运行首次开窗后才触发的任务。 |
| **从开始菜单或托盘打开** | 主窗口先显示，不等模型、网络或后台就绪。首次显示后按各自条件启动定时任务、每台电脑的 CodeAgent 凭据维护、已配置的跨机剪贴板接收、固定电脑上的 CodeAgent 共享中心等。关窗再开不会因为这次开窗重复执行已有调度的首次命令。 |
| **在工具页手动操作** | WeLink 黄区转发、红区粘贴板仍须各自手动启动；预约、系统压力记录、CodeAgent 本机共享沿用原有触发条件。后台运行不等于每个功能都已启用。 |
| **只运行 `jchocr`** | 不打开窗口。没有常驻后台时只临时运行推理，不建托盘、不注册热键、不启动更新或定时任务，也不改变登录设置。最后一个请求安全结束、且未转入常驻时，临时后台和引擎会退出。 |

**常驻后台会自动阻止电脑因空闲而睡眠**，无需设置，关闭主窗口后仍生效。屏幕仍可关闭，也可以锁屏或手动睡眠。退出后台即解除，不修改 Windows 电源计划。仅临时运行 `jchocr` 不会阻止睡眠。

在「设置 → 应用后台」查看「后台状态」：先看异常、正在执行或持续产生影响的重点，再按完整分组查看各能力的启动条件、状态和问题。查看不会启动功能、额外查询业务内容或更改设置。显示「无法确认后台状态」时，不再沿用上次的运行结论；可先关闭主窗口再从开始菜单打开，若旧版托盘还在，先从其菜单退出。持续失联可用安装包修复。后台异常后不自动重放中断的工作。

要更改下次登录行为，在「设置 → 应用后台」勾选或取消「登录时自动启动后台服务」，再点「保存启动设置」，也可用托盘菜单的「开机启动」。升级保留原有选择：旧版没有启动项、原本关闭或在 Windows 中禁用，升级后都不会擅自启用。看到「已被 Windows 禁用」时，可到 Windows「设置 → 应用 → 启动」检查。关闭自启不影响手动打开。

### 关窗、退出和维护

- **关闭主窗口（×）**只结束界面。若有前台任务，可取消关窗继续工作，或确认停止前台任务后关窗；后台任务、截图热键和更新检查继续运行。
- **跨机剪贴板的「最小化到托盘」**保留窗口和草稿，点击同一个工具箱托盘即可恢复。
- **右键托盘 →「退出」**才会关闭所有所属窗口，停止后台及共享 Xberg 引擎。有任务时先汇总并确认一次；取消不影响任务。确认后等待安全收尾，未能确认结束时按提示处理并重试，不视为退出成功。退出不改变下次登录设置。模型还在加载时仍可打开主窗口或截图复制。

常驻后台每 10 分钟从 CNB 检查一次正式版。首次启动或错过检查时，后台启动或唤醒 5 分钟后查一次，不逐次补查。新版自动下载并校验完成后，即使主窗口已关闭或 Windows 通知已禁用，后台也会独立弹窗。点击「立即安装」才会打开安装向导；短时占用或进行中的更新检查会自动让位并等待，安装包默认从局域网中心直连下载，中心未就绪时等下次检查或手动重试，未能启动时可在原窗口再次点击。关闭提示或选择「稍后再说」后，同一版本不再提醒。可随时在「关于」查看进度、检查更新或安装已下载的版本。

不在公司网络时，可设置 Windows 用户环境变量 `JCHTOOLS_UPDATE_SOURCE=CNB`，从托盘完全退出后重新启动，安装包就会从 CNB 正式仓库下载，沿用 Windows 系统代理策略。删除变量后重启恢复默认。下载失败不会自动切换来源。

**无需先卸载、关窗口或从托盘退出。** 请先保存工作。在向导中确认安装后，安装器会让旧主窗口收尾并退出，短时间内未退出时只强制结束能确认属于本安装的旧主窗口。旧后台和推理引擎也会结束，未完成的工作可能中断。安装器会覆盖安装包里的全部程序文件。遇到仍被占用的文件，自动切换到同一安装下的完整新版，不会让你逐个跳过文件。卸载仍要求先结束任务。

升级换目录时，安装器只迁移能确认属于原安装的快捷方式、更新入口和登录启动项，保留原来的自启选择。若 `jchocr` 被占用而暂未换成新版，卸载时仍会核对旧命令的归属。正在使用的命令请先关闭；来源不明或已被其他程序替换的文件不会删除。

只有磁盘空间不足时安装向导才会报错。目录不可写、文件被占用等非空间问题会自动改用当前用户可写位置完成整套安装，不显示其他错误框，也不会让主程序、后台或 `jchocr` 把安装状态当作错误提示。核实新版和启动入口、确认可以启动后，安装器会独立发起新版后台启动，不依赖完成页的勾选或点击，静默安装同样适用。完成页说明实际启动情况；已发起启动不等于后台已就绪。其他情况只记入[诊断日志](LOGGING.md#5-进程生命周期)，不会把未核实的安装显示为成功。无法确认旧程序已经退出时，为免出现第二套实例，不自动打开新版主窗口或启动新版后台，也不弹出安装错误。旧程序退出后，从开始菜单打开新版，在「关于」可查看实际版本。

升级和卸载默认保留个人设置、业务记录及历史、用户工作成果、可复用的音频组件和按原期限留存的诊断日志。升级不会重置最近一次自动检查时间或丢弃未决的安装回执。卸载仅移除本安装的程序、随包基础组件、启动项、快捷方式、通知入口和 `jchocr` 登记；清理只处理可重建缓存、已过期的更新包和确认不再使用的本安装临时文件，不碰其他安装、用户工作目录或归属不明的内容。

应用更新、音频组件下载和 `jchocr` 下载网络图片时会读取当前 Windows 用户的手动代理及例外列表，HTTPS 使用系统信任链校验证书。切换代理后重新发起请求即可，无需设置 PowerShell 环境变量。若企业网关重新签发证书，需由公司 IT 将对应的根证书部署到 Windows 信任库。仅配置 PAC 或 WPAD 的环境不在支持范围内。

<a href="https://slint.dev/"><img src="https://raw.githubusercontent.com/slint-ui/slint/v1.19.1/logo/MadeWithSlint-logo-whitebg.png" alt="Made with Slint" width="128"></a>

## 功能

| 想做什么 | 怎么用 |
|---|---|
| 解压嵌套压缩包 | 用「递归解压」一次处理多层压缩包。 |
| 清理重复文件 | 用「目录整理」先分析，确认移动和删除清单后再执行。 |
| 用固定链接分发文件 | 在[文件服务器](#文件服务器)配置本地文件，复制下载或更新时间查询地址。 |
| 截图识字 | 按 `Ctrl+Alt+O` 框选文字。命令行用 `jchocr --help`。 |
| 复制截图 | 按 `Ctrl+Alt+C` 框选，再按 `Ctrl+V` 粘贴。PNG 默认上限 1000 KB（1 KB = 1000 字节）；复制热键和大小上限都可在「截图 OCR」修改并保存。 |
| 整理文档 | 「转 Markdown」支持文档、图片和音视频。选择单个文件或粘贴文件路径，点击「开始转换」，结果保存在原文件旁，已有结果不覆盖。选择目录时仍可指定输出目录并批量转换。「MD 整理」可合并或拆分文件。 |
| 提交代码 | 「Git 工具」逐文件提交并推送，遇到冲突停止。需安装 Git for Windows。 |
| 检查代理配置 | 「代理管理」查看系统代理、环境变量与 Git 代理是否一致，可同步用户环境变量、设置 Git 全局代理，并测试三个站点的延迟。仅 Windows。 |
| [跨机剪贴板](openspec/specs/cross-clipboard/spec.md) | 两端更新后填写同一可信私有 Git 仓库。粘贴文字、图片或文件，原件合计最多 1 MB，按 Ctrl+Enter 发送。超过 10 KB 的文字只显示摘要。所有启用接收的电脑（含发送端）每 5 秒检查一次，后台识图、转 Markdown 后将文字写入剪贴板，转换结果不截断。图片、文件原件和文件名不加密，专用分支 `jch-clipboard` 仅保留最新提交，服务器可能保留旧对象。 |

同步代理时，以 [Windows 例外列表](https://learn.microsoft.com/en-us/windows/win32/wininet/enabling-internet-functionality#listing-the-proxy-bypass)为准，确认后**覆盖用户级 `NO_PROXY`，不合并旧值**。例如 `*.corp.example;127.0.0.1;192.168.*` 会转为 `.corp.example,127.0.0.1,192.168.0.0/16`。`100.10*` 这类数字前缀会拆成多个网段（需 [curl 7.86.0 或更新版本](https://curl.se/libcurl/c/CURLOPT_NOPROXY.html)）。只有 Windows 例外列表为空时，才默认使用 CodeAgent 中心 `10.242.201.214`。新开的终端生效，不改 Windows 过滤列表。

「已适配」表示命令行已采用可表达的规则，不必重复同步。curl 会同时匹配域名及其子域；`<local>` 补入常用回环名称和回环地址，与 `<-loopback>` 同时使用时只保留简单主机名 `localhost`、`loopback`，不再补入回环地址；单独的 `<-loopback>` 不自动补入回环范围。不能安全转换的模式（如 `*-dev.example.com`）仅在 Windows 生效，不会让整个父域绕过代理。

[Git 的 HTTP/HTTPS](https://git-scm.com/docs/git-config#Documentation/git-config.txt-httpproxy) 使用 libcurl，代理地址还受 Git 配置影响，SSH 不适用。[Bun 的当前实现](https://github.com/oven-sh/bun/blob/main/src/dotenv/no_proxy.rs)也支持 `*.example.com` 和端口限定，但这些不是 curl 的通用写法。同步使用两者都支持的域名、IP 和网段语法；旧版程序可能不支持网段。

还可以设置定时任务、预约内网会议室、记录最近 20 分钟的系统压力，或使用 [CodeAgent 凭据维护和模型共享](docs/codeagent-sharing-background.md)。

**视觉传输**：仅在明确获准用远程画面传送文件时使用。独立发送端 `jchsend` 用软件绘制，无需 GPU，每次循环播放一个文件的动态码（最多 100 MB）。
- Windows：发送端不随工具箱安装。在装有 Visual Studio C++ Build Tools 和 Windows SDK 的构建机上，从仓库根目录运行 `./tools/jchsend/build.ps1`。将 `tools/jchsend/bin/jchsend.exe` 单独复制到发送机，在该目录运行 `.\jchsend.exe C:\文件\file.zip`。
- Ubuntu 26 或 CentOS 7.9：将 `tools/jchsend/build.sh` 生成的单文件或本次发布可选附带的 Linux 发送端复制到可执行目录，运行 `./jchsend /文件绝对路径`。
- Windows 接收：打开「开发 → 视觉传输」，点击「框选接收」并框住完整动态码。文件校验通过后保存到系统「下载 → 视觉传输」，遇同名文件自动加序号。需要中止时点击「停止」；若工具箱自动最小化，可从任务栏恢复。
- 文件名转为 UTF-8 后超过 255 字节（例如 84 个汉字再加 `.txt`）时，两端都需使用新版。新版接收端仍能读取旧发送端的动态码。

[WeLink 黄区转发](openspec/specs/welink-forwarding/spec.md)：先在「设置」保存 WeLink 的 DB Key，再打开「开发 → WeLink 黄区转发」并点击「启动转发」。该功能仅使用已安装且获准的 GreeneTrans；不配置密钥不转发，保存也不会自动启动。关窗口不停止，点击「停止转发」才停止采集并保留未确认消息；下次手动启动会恢复这些待发项，不补发停机期间的新消息。「上传成功」表示 GreeneTrans 确认此包，不表示内网已收到。

旧日志不会阻止发送。未确认的包按 5、10、20、30 秒间隔自动重试，之后每 30 秒一次，期间继续采集；上传已完成但回执丢失时可能重复发送。短暂异常先自动恢复，持续一分钟再提示；需要登录、检查配置或保护待发数据时会立即提示。恢复后不再显示旧错误。

工具箱不修改 GreeneTrans 的通道、代理或认证。若公司环境调整后托盘后台仍沿用旧环境，从托盘退出整个工具箱，再重新打开并手动启动转发；仅关窗口不会重启后台。

[红区粘贴板](openspec/specs/red-zone-clipboard/spec.md)：打开「开发 → 红区粘贴板」并点击「启动」后，用 Windows 原生 `Ctrl+C` 复制纯文字或一张图片。每 5 秒最多上传一次，期间只取最后一份，统一覆盖 `jchtools_red_clipboard_v1.zip`。页面显示最近 10 条上传记录（时间、类型、大小、结果与失败原因），不显示剪贴板内容。不支持文字与图片混合或复制文件；不用时请点击「停止」，关闭窗口不会停止。启动前已有的内容不上传，工具箱只确认本地上传，不处理红区接收。

「红区粘贴板」和 WeLink 黄区转发使用同一个 GreeneTrans 客户端，不需要为普通启动和上传额外设置工具箱注册表授权。请在允许覆盖上述固定文件的原通道使用；工具箱不提供改通道的设置。若最近记录显示「未确认」，工具箱会暂停后续同名上传，避免迟到的旧请求覆盖新内容。

### 文件服务器

在「文件 → 文件服务器」选择本机 IPv4，填写 URL 路径和本地文件绝对路径，保存后分别复制下载和更新时间查询地址。可以添加多个文件，共用一个端口，默认 `47863`。端口被占用时不会自动换号，请释放端口或修改后重新保存。

**仅用于可信局域网。** HTTP 明文、无需登录。IP 只决定复制出来的地址，从其他网卡也能下载。只发布指定文件，不能浏览目录或上传。

例如把 `D:\publish\report.pdf` 发布到 `/files/report.pdf`：

- 下载：`http://192.168.1.20:47863/files/report.pdf`
- 查更新时间：`http://192.168.1.20:47863/files/report.pdf/updated-at`，返回纯文本 Unix 毫秒时间戳。若替换文件时保留原修改时间，单靠此接口无法识别变化。

没有下载时手动替换原文件即可，地址不变，不保留历史。文件不存在时返回 `404`，放回后自动恢复。支持 `HEAD` 和分段下载；续传时同时发送 `Range` 和携带原 `ETag` 的 `If-Range`，收到 `206` 才追加，`200` 则从头覆盖。

关窗后仍可下载，退出托盘后台才停止，下次常驻启动自动恢复。删除发布项不删除本地文件，清空后释放端口。回退版本前如不希望以后恢复发布，请先清空发布项。

### 给同事分发秒启工具箱更新

在中心电脑 `10.242.201.214` 打开「文件 → 文件服务器」，在顶部「秒启工具箱更新包」选择从 CNB 下载的正式安装包，使用端口 `47863` 并保存。这里会显示文件名和完整路径，也能打开所在文件夹。以后直接覆盖这个文件，或重新选择新版并保存。本地文件无须改名，对外地址固定为 `http://10.242.201.214:47863/JchTools-Setup.exe`。

同事的工具箱通过 HTTPS 向 CNB 查版本、长度和 SHA-256，通过 HTTP 直连中心下载安装包，无需设置系统代理例外。中心不可达、安装包还没换新或校验不符时，不安装，也不回退到 CNB 下载。更新时间接口照常可用，但不参与更新判断。旧版客户端需先升级到支持此方式的版本。

中心页另有独立的「OMP」项。选择本地 EXE 并保存后，下载地址为 `http://10.242.201.214:47863/omp.exe`，更新时间地址为 `http://10.242.201.214:47863/omp.exe/updated-at`，无需 CNB。

## 使用前请注意

- **先用副本试跑。** 解压成功后会永久删除源包和分卷。目录整理也可能永久删除文件，不进回收站，无法撤销。
- **跨机剪贴板**无法保存接收记录时，会等存储恢复再写入剪贴板。若写入时意外退出，重启后无法确认是否写入的消息不会自动重放，以免覆盖新复制的内容。看到提示后，若没收到消息，请在发送端重发。
- **关窗不等于停止后台。** 每台电脑首次显示主窗口后运行 `codeagent -p hello`，成功后才同步凭证。此后固定每 30 分钟执行，可能联网并消耗额度，不可关闭或调整周期。失败详情见「CodeAgent → 凭据维护」。仅登录 Windows 不触发这条命令。
- **软件使用统计。** 秒启工具箱常驻运行时每天最多向固定内网中心明文上报一次本人工号、软件名称和版本；启动时不上报，不采集各工具的操作或内容。仅中心本机能查看累计使用天数，不能作为考勤。[了解统计范围](docs/codeagent-sharing-background.md#软件使用统计)
- **基础 OCR 和文档转换离线可用。** 安装包已带模型，不必手填目录，也不依赖 FFmpeg 或音频模型。在「设置 → 共享组件与下载 → 文档与 OCR」可点击「检查已安装组件」。截图有问题时，在「设置 → 应用后台 → 截图识别」的「服务维护」中使用「检查 / 修复组件」「重试后台连接」或「重试模型加载」；组件缺失或不兼容时用安装包修复或重装，不另行下载截图组件。
- 音视频转录另需在「设置 → 共享组件与下载 → 音视频转写」点击「下载 / 补齐音频转写资产」；下载会验证服务器证书，并检查文件大小和摘要。CodeAgent 共享使用明文传输，仅在可信内网启用。
## 命令行图片识别

`jchocr` 每次只识别一张图片，不弹窗。安装后可直接在终端运行，无需先打开工具箱或设置环境变量。本地图片可离线识别；仅给出 HTTP(S) URL 时才下载图片。`jchocr --help`（或 `jchocr help`）及 `jchocr --version` 不需要模型。

如果升级时旧命令仍被占用，主程序照常安装，命令释放后会在下次启动后台时自动补齐。其他程序占用的同名命令不会被替换。

- **输入四选一**：`jchocr <图片绝对路径或 HTTP(S) URL>`、`jchocr --stdin`（原始图片字节）、`jchocr --base64 <值>` 或 `jchocr --base64 -`（从标准输入读 Base64）。两种标准输入都须在写完后关闭输入流（EOF）；空输入是输入错误，不是无文字。常见格式有 PNG、JPEG、BMP、GIF、TIFF、WebP（以引擎支持为准）。
- **成功读 stdout**：默认返回 UTF-8 原文并保留空格和换行，`--json` 返回 `{"ok":true,"text":"..."}`。无文字也成功：默认无输出，JSON 的 `text` 为空字符串。
- **失败读 stderr**：默认返回错误说明，`--json` 返回 `{"ok":false,"error_kind":"...","error":"..."}`。按退出码与错误类别处理，无需解析中文消息。

| 退出码 | 含义 |
|---|---|
| `0` | 成功，包括无文字 |
| `1` | 下载（`network`）、识别（`inference`）或运行（`runtime`）失败 |
| `2` | 参数（`usage`）或图片输入（`input`）错误 |
| `3` | 无法定位共享 Xberg 或所需 OCR 资产缺失（`xberg`），用安装包修复或重装 |

机器调用以退出码 `0` 和完整的 stdout 结果为准；无输出或只收到残片不能单独证明成功。可处理的 `Ctrl+C` / `Ctrl+Break` 返回 `1` / `runtime`（stderr 仍可写时）；可处理的输出写入失败也返回 `1`，下载和推理超时保留对应错误类别。强制结束进程或通道已丢失时，不保证能返回错误或退出码。中断只取消这次请求，不重发识别，也不影响其他调用、截图或转换；已经提交的工作可能仍须在后台收尾。

<details>
<summary>开发与需求文档</summary>

## 从源码构建

使用当前选中的 Windows x64 MSVC Rust 工具链（最低 Rust 1.98.1），安装 Visual Studio C++ Build Tools 和 Windows SDK。项目不锁定 Rust 版本，可使用兼容的 stable 或 nightly。可用 `./scripts/fetch-7zip.ps1` 获取构建所需的完整 7-Zip。

| 目的 | 在仓库根目录执行 |
|---|---|
| 只调试主界面 | `cargo run --bin JchTools`。不组装随包后台和运行资产，不代替完整调试环境。 |
| 完整本地调试 | `./scripts/prepare-dev.ps1` 默认组装 Debug（动态预览、含性能埋点）；`./scripts/prepare-dev.ps1 -Debug:$false` 组装 Release（与 Release 安装包相同的原生界面）。脚本打印本次独占的 `.tmp/prepare-dev-<唯一ID>/payload/` 和三个程序入口路径，从该目录运行 `JchTools.exe` 或 `jchocr.exe`。两种模式都不需要 ISCC，不安装、不写启动项或 WindowsApps，不是便携交付。 |
| 生成本地安装包 | 运行 `./scripts/package-windows.ps1`。构建脚本核验固定的 Inno Setup 6.5.4 编译器、加载器和引擎，用 MSVC 编译安装向导，最终只交付一个安装包。默认 Release，输出 `dist/秒启工具箱-安装版-x64-<版本>-<UTC时间戳>.exe`；可加 `-Debug`，或用 `-DestinationRoot` 指定独占输出目录。本地打包与 `check.yml` 的构建均不是正式发布。 |

完整 Release 开发目录和 Release 安装包均原生编译主窗口和截图窗口；完整 Debug 开发目录和 Debug 安装包（含快照）使用动态预览。直接运行 `cargo run --bin JchTools` 或用默认特性执行 `cargo build --release` 仍使用动态预览。在源码仓库内运行动态预览版时，保存界面文件后直接在原窗口预览，不需要截图或重启；语法错误会保留上一次可用的界面。修改 Rust 代码或改变与 Rust 交互的属性、回调和数据类型后需要重新构建。脱离源码目录运行动态预览版时，使用构建时内嵌的界面。完整组装的 `BUILD-INFO.json` 记录实际界面模式：`ui_mode` 为 `native`（原生编译）或 `live`（动态预览）。

两种组装使用相同的基础组件、清单和校验。`-Offline` 仅复用匹配并通过校验的 Xberg 锁与下载、7-Zip 输入及 Rust/Cargo 缓存；打包还需要固定的 Inno Setup 工具，可先在联网构建机运行 `./scripts/prepare-windows-build.ps1` 缓存官方归档。不匹配或缺输入即失败，不确认引擎最新。正式发布必须在线锁定当时最新的正式 Xberg，不能用离线或 Debug 构建替代。

| 工程入口 | 职责 |
|---|---|
| [`apps/desktop/main.rs`](apps/desktop/main.rs) → [`crates/gui/`](crates/gui/) | 根包的 `JchTools` 入口和前台装配。[`ui/app.slint`](ui/app.slint) 由独立的 [`crates/ui/`](crates/ui/) 提供开发预览和发布界面。 |
| [`apps/background/`](apps/background/) → [`crates/screenshot/`](crates/screenshot/) | 后台 Cargo 目标 `jchtools-background` 的实际产物在完整组装时命名为 `JchTools.Background.exe`，承载托盘、更新、后台能力和共享引擎。截图热键、捕获和结果窗属于截图功能；结果窗使用 [`apps/background/ui/result.slint`](apps/background/ui/result.slint)，与主窗口按相同模式构建。旧 `snap-ocr-worker.exe` 仅用于识别和迁移，不是另一个可运行入口。 |
| [`apps/jchocr/`](apps/jchocr/) | 独立控制台入口 `jchocr.exe`，与前台共用同一安装的后台和推理资产。 |
| [`crates/foundation/`](crates/foundation/) · [`crates/assets/`](crates/assets/) · [`crates/xberg/`](crates/xberg/) | 分别维护应用身份、路径和工具运行合同、共享资产及更新、推理相关代码。侧栏和后台共用[工具与能力目录](crates/foundation/src/tool_catalog.rs)；托盘、更新等非工具能力不进入工具列表。 |

### 企业代理下的 HTTPS 下载

应用下载复用 [统一客户端](crates/foundation/src/download_http.rs)，每一跳重新匹配目标的系统代理例外。代理建立隧道时若返回 502、503、504，会在原超时内向同一代理再试一次。代理仍无法连接时，按现有策略直连一次。系统暂时查不到吊销信息时按平台尽力检查。未知签发者、证书过期、域名错误或已知吊销时停止，不会绕过校验。

Git 工具及跨机剪贴板优先保留 Git 和环境的显式配置，缺省时使用 Windows 手动代理。Git 的证书验证由 Git 自己执行，使用自带 CA 库的 Git 可能需要由管理员配置系统信任链。WeLink 和 CodeAgent 内网连接保持直连。详见 [联网开发与回归要求](AGENTS.md#41-联网代理与证书p-03p-09p-10)。

### 品牌图标与发布证据

品牌图形统一由 `scripts/make-icon.py` 生成。调整图形后运行 `python scripts/make-icon.py`，同步应用、托盘、安装器图标、向导位图及来源清单；`python scripts/make-icon.py --check` 只核对，不改文件。

在同一干净提交上分别运行单元测试和静态检查，保留 `.tmp/` 中的报告和对应回执。正式发布确认后，`delivery.jsonl` 同目录生成 `delivery-evidence.json`，按原件提交关联本机可核对的证据，不改写 `release-record.json`。缺少对应报告、摘要不符或无法关联时标为 `NOT VERIFIED`；版本号相同不代表提交相同。发布修复须提高版本号，不能覆盖旧原件。

两个渠道均在本机保存交付证据。汇总失败不必重新发布：可在保存验证报告的机器上运行 `python -m scripts.release_evidence <交付日志路径> --output <新摘要路径>`。同时提供 `--record <记录> --installer <安装包>` 可核对原件；核对 CNB 原件还需加 `--cnb`。此命令只做本地关联，不查询发布平台或重新发布。

### CNB 安装包发布

真实发布或隔离联调须单独授权。由一名发布者串行操作同一渠道；当前结果未决时不并行推进下一版。CNB 正式发布由 Windows 发布机独立完成，不等待 GitHub 产品发布或两端一致。应用更新以 CNB 正式索引为准，从不切换到 GitHub。

CNB 联网打包优先用 `gh api` 查询 7-Zip 和 Xberg 正式版本。若 `gh` 默认登录不可用且未指定 `GH_TOKEN` 或 `GITHUB_TOKEN`，仅为这两项查询临时使用本仓库已有的 Git 登录，不弹出登录窗口、不修改账号配置。未安装 `gh` 或没有可用登录时，保留原有 HTTPS 查询方式。离线调试打包和使用原件续办不查询 GitHub。

在已登录 CNB 的 Windows 发布机上执行 `python scripts/publish-cnb.py --release`，默认只构建并发布 Windows 安装包，不启动 WSL。需先通过 `cnb login` 或 `CNB_TOKEN` 授权，凭证不写入脚本、命令行或日志。脚本先取得本机发布锁，核对匿名索引前序和所选产物的目标版本坐标，再在线确认当时最新的正式 Xberg、构建一次 Windows Release 安装包。只有这次新正式发布明确加 `--include-linux` 时，才用 WSL 编译并发布同版的 CentOS 7.9 x86_64 `jchsend`；此时默认 WSL 发行版须能运行 `tools/jchsend/build.sh`，具备 C 编译器、链接器、`readelf` 和 X11 构建所需的库。Xberg、7-Zip 等构建依赖仍按原批准的 GitHub 来源获取和校验，不需要 `gh`，也不表示要发布 GitHub 产品。拒绝预发布号、已占用版本和版本回退；任何构建失败都不会上传旧包。

本次中文名 EXE 和 `release-record.json` 保存在独占的 `.tmp/cnb-delivery-<uuid>/original/`，加 `--include-linux` 时同目录另有 `jchsend`。同级有 `delivery.jsonl`，脚本打印准确路径。记录绑定源码提交、完整版本和本次原件的长度及 SHA-256。需要恢复时保留整组原件与记录，先匿名回读远端，再显式续办或修复；不要重编同版，遇到内容冲突或新版本已推进时停止。含空格路径请加引号。

| CNB 操作 | 命令 |
|---|---|
| 新正式发布，仅 Windows（需另获授权） | `python scripts/publish-cnb.py --release` |
| 新正式发布，同时编译并发布 Linux 发送端（需另获授权） | `python scripts/publish-cnb.py --release --include-linux` |
| 用本次原件续办缺失阶段 | `python scripts/publish-cnb.py --release --record <记录> --installer <原件> --resume` |
| POM 和记录中的原件已齐，仅修复正式索引 | `python scripts/publish-cnb.py --release --record <记录> --repair-index <原件>` |

续办和修复按原记录确认是否包含 Linux 发送端，不重编，也不接受 `--include-linux`。正式存储根为 `https://maven.cnb.cool/jchanghong/maven/-/packages/com/jchtools`，安装包相对路径为 `installer/<完整版本>/installer-<完整版本>.exe`，发送端为 `jchsend-centos7-x86_64/<完整版本>/jchsend-centos7-x86_64-<完整版本>.bin`。发布不回下载 EXE；如果本轮包含发送端，则必须匿名回读并校验长度和 SHA-256。确认本轮应交付的全部原件后才更新 `stable-index`。发送端下载后可改名为 `jchsend` 并用 `chmod +x jchsend` 授权执行；需要可用的 X11 会话与系统 X11 客户端库，不需要 GTK 或 OpenGL。仅修复索引不重传原件。Windows 客户端实际下载后仍会校验完整内容。

不带参数的 `python scripts/publish-cnb.py` 仍在已登录的 Windows 构建机独立构建 Debug 快照，覆盖 CNB 的 `latest` 固定地址并登记元数据，不改正式索引，也不通知客户端；这不是正式发布。

隔离联调先执行 `python scripts/publish-cnb.py --prepare-verification --verify-group <隔离组>`，组名为 `verify` 加 8～32 位小写十六进制字符，生成 `.tmp/cnb-verification-<唯一ID>/` 中本次隔离原件与记录。隔离初发可执行 `python scripts/publish-cnb.py --release --verify-group <隔离组> --record <记录> --installer <原件>`，不带 `--resume`；隔离续办和仅修复索引沿用上表参数并另加同一 `--verify-group <隔离组>`。隔离的发布和下载地址在正式存储根后追加 `/<隔离组>`，不要求 GitHub 公布，也不推进正式索引。正式记录与隔离记录不可互换，不把隔离构建分发给正式用户。不带 `--release` 加同一选项时，调试快照也只覆盖隔离组。

### GitHub 可选发布

在 Windows 发布机上用 `gh auth status` 确认已登录 `github.com`。账号需具有 `jchanghong023/JchTools` 发布权限。先将要发布的提交推送到远端默认分支，并保持工作区干净。获得本次发布授权后执行：

```powershell
python scripts/publish-github.py --release
```

脚本只操作 GitHub，不发布 CNB。预检仓库、权限、提交和版本后，本机复用 Cargo 编译缓存与已校验的资源，在线确认最新正式 Xberg，构建一次 Release。不要清空 `target/` 或依赖缓存。普通 [Windows 云端打包](.github/workflows/check.yml) 只生成普通构建工件，不发布，不能用于续办。

安装包和 `SHA256SUMS.txt` 直接上传至草稿。核对 GitHub 报告的 EXE 长度、SHA-256 和校验清单中的实际下载名，不回下载 EXE。缺少摘要或附件有冲突时不公开。只有正式标签指向该提交、公开附件和最新版指向都确认后，才算 GitHub 发布成功。可从打包计时、上传和确认日志及命令输出查看实际耗时。

保管 `.tmp/github-delivery-<唯一编号>/original/` 中的安装包和 `release-record.json`，同时保留本次及各次续办目录中的 `delivery.jsonl` 和确认后的 `delivery-evidence.json`。不要在未决期间清理或移动原件。上传中断或公开结果不确定时，在原发布机使用打印的路径：

```powershell
python scripts/publish-github.py --release --resume --record "<记录路径>" --installer "<原安装包路径>"
```

续办只补缺项，不重编、不重传已核实的附件。已公开时仅核对结果。若本机记录或原件确实丢失且无法恢复，另获明确授权后才可用更高版本执行 `python scripts/publish-github.py --release --supersede <未决本机编号或完整草稿标签>`。不覆盖旧标签、附件或记录。替代发布中断时仍按新原件正常续办。

### 单元测试

离线隔离的 Rust 单元测试（UT）在仓库根目录运行：

```powershell
python scripts/ut.py
```

每次运行全部 24 个包（含根 bin、统一后台、截图核心、`jchocr` 及其余工作区包）。独立测试程序按可用 CPU 数并行，最多同时运行 8 个；同一程序内的用例串行执行，避免环境变量和日志状态互相干扰。逐包报告产品可执行行覆盖率，并在 `uncovered.txt` 列出未覆盖行，供查漏补缺，不设最低比例。仅生成代码且无产品可执行行的包标为 `N/A`。测试失败、包清单不符或覆盖数据采集失败仍不通过。

UT 不访问网络、不启动外部程序或桌面窗口、不读真实注册表与账号，外部依赖一律以替身替代，日常可直接运行，无需另行授权。静态检查独立运行 `python scripts/static_check.py`，不与 UT 混跑。产品构建、打包与发布见上方各节。

### 端到端功能验收

按[全局约束 P-24](openspec/specs/application-contract/spec.md#requirement-p-24-需求驱动的端到端功能验收)，只在开发机上按日常使用方式操作原版工具箱，不使用虚拟机或沙箱。Python 3.13 首次使用时运行 `python -m pip install pytest pywinauto pywin32 psutil`。这些依赖不随产品安装。

```powershell
python scripts/e2e.py        # 只看计划，不编译、不启动
python scripts/e2e.py --run  # 增量编译当前工作区的主程序并在本机验收
```

常规验收使用本轮临时资料，实际执行递归解压、目录整理、MD 合并与拆分，用系统 Git 逐文件推送到本机临时上游、只读诊断仓库代理，并核对切换工具后的目录和跨机剪贴板草稿。不会发送草稿。结果写入 `.tmp/e2e-<唯一编号>/report.json`。外观和布局由人工检查。

`python scripts/e2e.py --special` 只列专项。获准后在 `--run --special` 后用 `--condition` 指定一个流程：`proxy-management/dual-path-latency` 会由工具箱测试三个既定站点；`system-pressure-logging/live-csv` 会使用当前源码离线组装完整开发目录，启动、停止压力记录并核对实际 CSV。已有记录文件不会被覆盖。

默认复用 Cargo 构建缓存，只启动本次构建确认的 `JchTools.exe`。编译失败或无法确认产物时停止，不回退到安装版或旧文件。报告分列编译和验收耗时。此方式与直接调试主界面一样，不组装随包后台和模型；要验收已备好的完整开发目录，加 `--payload DIR` 指定 `JchTools.exe` 所在目录，跳过编译。

程序会像平时一样使用已有设置，可能刷新凭据、运行已启用的任务和检查更新。请保持窗口在前台；执行器不接管已打开的主窗口，结束时只关闭本轮主窗口，后台照常运行。常规验收不卸载、重装或清除应用数据，不替代单元测试和静态检查。

## 需求与工程入口

已批准需求以 [OpenSpec](openspec/specs/) 为准：[全局约束](openspec/specs/application-contract/spec.md) · [视觉传输](openspec/specs/visual-file-transfer/spec.md) · [文件服务器](openspec/specs/file-server/spec.md) · [文件整理](openspec/specs/directory-organization/spec.md) · [递归解压](openspec/specs/recursive-extraction/spec.md) · [MD 整理](openspec/specs/markdown-organization/spec.md) · [转 Markdown](openspec/specs/markdown-conversion/spec.md) · [截图 OCR](openspec/specs/screenshot-ocr/spec.md) · [共享引擎](openspec/specs/shared-inference/spec.md) · [Git](openspec/specs/git-file-publishing/spec.md) · [凭据维护](openspec/specs/codeagent-token-maintenance/spec.md) · [模型共享](openspec/specs/codeagent-model-sharing/spec.md) · [定时任务](openspec/specs/scheduled-tasks/spec.md) · [会议预约](openspec/specs/meeting-booking/spec.md) · [系统压力](openspec/specs/system-pressure-logging/spec.md) · [WeLink 黄区转发](openspec/specs/welink-forwarding/spec.md) · [红区粘贴板](openspec/specs/red-zone-clipboard/spec.md) · [代理管理](openspec/specs/proxy-management/spec.md)

[CodeAgent 模型共享](docs/codeagent-sharing-background.md#中心模型目录与节点验证)由中心统一管理模型 ID 和默认项。普通电脑点击「测试连通性」即可同步目录；开启共享后自动用本机凭据逐项验证，只为通过的模型接单。自动验证消耗计入本机每日共享限额。

[构建与验证](AGENTS.md) · [诊断日志](LOGGING.md) · [第三方许可](THIRD_PARTY_NOTICES.md)

</details>
