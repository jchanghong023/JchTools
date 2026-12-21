# Spec Delta

## MODIFIED Requirements

### Requirement: PM-02 以系统代理为准的一致性检查

系统代理开启时，系统 MUST 以系统代理为基准逐项检查环境变量（http、https、all_proxy、NO_PROXY）与 Git 全局通用代理 `http.proxy`（适用于 HTTP 和 HTTPS）：缺失、地址不一致、空字符串值、解析不出主机端口或协议明显错误分别标示。Windows 例外和 curl `NO_PROXY` MUST 分别按各自语法解析，按 PM-04 确定的目标范围比较；无法等价表示的规则不得标为一致。页面顶部 MUST 给出一句话诊断结论，下列逐项状态。

#### Scenario: PM-02 环境变量缺失
- **WHEN** 系统代理开启而对应环境变量没有配置
- **THEN** 该项标示未配置，顶部结论指出命令行因此可能无法联网

#### Scenario: PM-02 例外写法语义等价
- **WHEN** 系统代理例外写为 `*.corp.example`，`NO_PROXY` 写为 `.corp.example`
- **THEN** 两者一致，不要求添加系统列表之外的地址

#### Scenario: PM-02 两侧分别使用自己的语法
- **WHEN** Windows 过滤列表为 `*.corp.example;127.0.0.1`，命令行值为 `127.0.0.1,.CORP.example`
- **THEN** Windows 列表展示使用半角分号，命令行保留逗号写法，比较忽略顺序、域名大小写与重复项；额外直连范围标为不一致。若命令行值照抄 Windows 分号或 `*.` 写法，则指出命令行格式错误

#### Scenario: PM-02 系统代理关闭只显示
- **WHEN** 系统代理未开启
- **THEN** 只显示三处配置，不作一致性判断、不给出不一致结论，同步按钮不可用

### Requirement: PM-04 直接同步用户环境变量

系统代理开启时，页面 MUST 提供同步动作，只写用户级变量：http、https 端点，存在 socks 端点时才设 `all_proxy`。Windows 例外列表有值时 MUST 只按其可转换规则生成 curl `NO_PROXY` 并覆盖旧值，列明跳过项，不合并任何旧规则。仅列表为空时使用 CodeAgent 固定中心 IP 作为例外。系统级残留无法清除时明确说明。MUST NOT 改写 Windows 过滤列表、写系统级变量或要求管理员权限。MUST 列明每项旧值到新值（清除的标明清除）并确认；取消或确认时发现配置已变化均不写入。写入后 MUST 刷新页面并按 PM-03 说明生效范围。

#### Scenario: PM-04 确认后同步
- **WHEN** 用户点同步并确认列明的变更
- **THEN** 仅写入可同步且已确认的用户级变量；页面刷新后显示实际生效值与未能同步的项

#### Scenario: PM-04 取消不写入
- **WHEN** 用户在确认前取消
- **THEN** 环境变量保持原值，不发生任何写入

#### Scenario: PM-04 无 socks 不设 all_proxy
- **WHEN** 系统代理没有 socks 端点而用户级残留 `all_proxy`
- **THEN** 同步将其清除，不新设 `all_proxy`

#### Scenario: PM-04 混合规则不整表放弃
- **WHEN** Windows 过滤列表为 `*.corp.example;127.0.0.1;<local>`，持久生效的命令行例外为 `.existing.example`
- **THEN** 预览目标仅为 `.corp.example,127.0.0.1`，明确覆盖旧值并列明跳过的 `<local>`，不擅自替换成 `localhost` 或 `*`。若列表全部无法转换，预览清除旧例外，不扩大直连范围

#### Scenario: PM-04 仅补中心主机
- **WHEN** Windows 过滤列表为空，命令行例外未设置，系统代理已开启
- **THEN** 预览的 `NO_PROXY` 为 `10.242.201.214`，说明该规则适用于该 IP 的所有端口；不写协议、端口、路径或额外网段

#### Scenario: PM-04 已覆盖中心
- **WHEN** 系统列出中心 IP、包含中心的 IP 范围或全部直连，旧命令行例外包含其他范围
- **THEN** 仅按系统转换，不额外补同一地址；系统要求全部直连时目标值仅为 `*`，旧值为 `*` 而系统不是全部直连时覆盖旧值

#### Scenario: PM-04 无法安全合并
- **WHEN** Windows 例外含不可转换规则，旧 `NO_PROXY` 含 Windows 通配符或其他错误写法
- **THEN** 旧值仅用于诊断及确认前后比较，不尝试合并，不阻止覆盖。列出可转换的新值，确认后写入；再次同步不重复写入
