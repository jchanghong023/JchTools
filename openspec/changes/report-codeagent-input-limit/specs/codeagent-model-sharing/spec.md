## MODIFIED Requirements

### Requirement: CS-03 固定 OpenAI 入口

中心 MUST 提供唯一的客户端 Base URL，支持 `GET /v1/models` 和 `POST /v1/chat/completions`。所有分发、重试和响应转发都由中心完成。

#### Scenario: 多客户端接入
- **WHEN** 外部 OpenAI 兼容客户端使用相同中心地址和符合 CS-11 的本人账号
- **THEN** 模型列表使用 `object: list` 和 `data`，列出中心已配置的模型，初始仅含 `deepseek-v4.1-flash-1017`。对话请求通过同一入口返回结果，模型接口不向客户端返回节点清单、跳转地址或上游密钥。

#### Scenario: 请求无法受理
- **WHEN** 尚未提交响应且出现请求格式错误、模型未知、无可用节点（全部明确耗尽额度的情况见 CS-07）或总时限届满
- **THEN** 分别返回 HTTP 400、404、503、504 和含 `error.message`、`error.type`、`error.code` 的脱敏 JSON。参数错误不触发节点恢复。

#### Scenario: 上游拒绝过长输入
- **WHEN** 共享对话尚未提交响应，上游返回 HTTP 413
- **THEN** 代理 MUST 返回脱敏的 HTTP 413，不重放、不换机、不刷新凭据、不触发节点冷却。能确认输入上限和实际 Token 数时返回 context_length_exceeded、上限、实际值和超出量，否则只报告请求过大。不得回显上游原文或截断请求。本地 8 MiB 限制不变。
