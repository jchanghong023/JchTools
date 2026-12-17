# CodeAgent 网关接入参考

本文记录 OpenAI Chat Completions 客户端与 CodeAgent 上游网关之间的协议差异。下文的 URL、认证和请求参数均指上游，不是外部 Agent 的接入地址。外部客户端配置、账号白名单和默认值见[模型共享部署说明](codeagent-sharing-background.md)。

资料来自 OMP 源码版本 `7681ae23e3` 的接入笔记。原作者用模拟请求核对过 URL、请求头和 JSON，尚未连接真实网关。文中的配置值和兼容处理反映该版本客户端的行为，网关实际强制要求哪些字段仍需联调确认。

## 上游请求

```http
POST /api/v2/chat/completions HTTP/1.1
Host: snapengine.cida.cce.prod-szv-y.dragon.tools.huawei.com
Content-Type: application/json
Accept: text/event-stream
x-auth-token: <CodeAgent Token>
```

完整请求地址为 `https://snapengine.cida.cce.prod-szv-y.dragon.tools.huawei.com/api/v2/chat/completions`。使用 HTTPS，路径中不要再拼接 `/v1`。

下面的请求示例开启高强度思考，使用 SSE 接收回复。

```json
{
  "model": "deepseek-v4.1-flash-1017",
  "messages": [
    { "role": "user", "content": "你好" }
  ],
  "stream": true,
  "stream_options": { "include_usage": true },
  "store": false,
  "max_tokens": 49152,
  "thinking": { "type": "enabled" },
  "reasoning_effort": "high",
  "tool_stream": true
}
```

## 认证与凭据更新

JchTools 的 [CodeAgent 本地 Token 维护规格](../openspec/specs/codeagent-token-maintenance/spec.md)（CA-02、CA-03）说明了凭据来源。现有功能将解密后的 Token 写入 Windows 当前用户注册表 `HKCU\Environment`，值名为 `JCH_CODEAGENT3_X_AUTH_TOKEN`，类型为 `REG_SZ`。

OMP 处理上游认证的方式如下。

- 启动时直接读取当前用户注册表并缓存。进程继承的环境变量可能仍是旧值。
- 将 Token 原值写入 `x-auth-token`，不加 `Bearer` 前缀。移除 `Authorization`、`x-api-key` 和 `api-key`，禁用 HTTP 重定向。
- 认证被拒后重新读取一次注册表。读取成功时，新值从下一次请求生效。读取失败时保留原缓存。已被拒绝的请求不自动重发。

中转时应由服务端设置上游凭据，避免透传客户端提供的同名认证头。日志和返回给客户端的错误信息应隐藏凭据及敏感正文。

## 模型与请求字段

| 项目 | OMP 的上游配置与处理 |
| --- | --- |
| 模型 | 记录中的示例为 `deepseek-v4.1-flash-1017`。发送时省略提供商前缀 `codeagent/`。按[共享规格 CS-14](../openspec/specs/codeagent-model-sharing/spec.md)，规范化后的模型 ID 必须与中心目录精确匹配，探测和业务调用使用相同 ID |
| 输入 | 文本，未声明图片支持，不支持直接传入 PDF |
| 上下文 | 409600 tokens，预留最大输出后输入预算为 360448 tokens。分词器为 `deepseek-v3` |
| 输出上限 | 使用 `max_tokens`，默认值和上限均为 49152。超出时截到上限，不发送 `max_completion_tokens` |
| 消息角色 | 使用 `system`、`user`、`assistant`、`tool`。模型配置不支持直接发送 `developer` |
| 开启思考 | 同时发送 `thinking.type = "enabled"` 和 `reasoning_effort`，强度可取 `low`、`high`、`max`。单独指定强度不足以开启思考 |
| 关闭思考 | 将示例中的 `thinking` 改为 `{"type":"disabled"}`，省略 `reasoning_effort` |
| 工具调用 | 支持函数调用和流式工具调用。可传 `tools`、`tool_choice`。即使没有工具定义，OMP 也发送网关扩展字段 `tool_stream: true` |
| 采样 | 可选 `temperature`、`top_p` |

## SSE 响应与多轮对话

按 SSE 事件读取 `data:` 内容。遇到 `[DONE]` 结束，其余数据按 JSON 解析。逐个处理 `choices` 中的增量，并独立检查顶层 `usage`，避免在 `choices` 为空时漏掉用量。

| 增量字段 | 含义 |
| --- | --- |
| `choices[].delta.content` | 正文片段 |
| `choices[].delta.reasoning_content` | 思考片段，与正文分开处理 |
| `choices[].delta.tool_calls` | 工具调用片段，可能跨多个事件 |

多轮工具调用时，保留上游返回的完整 `assistant` 消息，包括工具调用和后续请求所需的推理字段。只保留正文可能导致下一轮历史消息校验失败。

请求中设置 `stream_options.include_usage: true` 可请求用量统计。思考用量优先读取 `usage.completion_tokens_details.reasoning_tokens`，缺失时读取 `usage.output_tokens_details.reasoning_tokens`。输出总量已包含思考用量，不能重复累加。

## 联调时需要核对的事项

- HTTP 400 优先核对请求参数、思考开关和工具调用历史。401 检查凭据有效性，429 检查限流和配额。
- 上游 403 表示网关拒绝本次请求，具体原因需要结合节点日志和网关记录核实。共享节点向上游提交本机凭据，客户端白名单账号不随请求转发。两类 403 的排查方法见[共享说明](codeagent-sharing-background.md#请求失败时先看错误码)。
- 真实网关的非流式请求支持、限流、并发上限、凭据有效期和其他可用模型均未确认。现有材料只覆盖 Chat Completions，无法据此确认 Responses API 或模型列表接口可用。

## 原始实现索引

以下路径位于 OMP 的 `7681ae23e3` 版本，便于回查。

| 内容 | 源文件 |
| --- | --- |
| 凭据读取、请求发送与错误脱敏 | `packages/coding-agent/src/config/codeagent-provider.ts` |
| 网关和模型配置 | `packages/catalog/src/compat/rules/providers/codeagent.kdl` |
| 认证规则 | `packages/catalog/src/compat/rules/auth/codeagent.kdl` |
| 请求组装与 SSE 解析 | `packages/ai/src/providers/openai-completions.ts` |
| 思考参数转换 | `packages/ai/src/providers/openai-shared.ts` |
| 认证失败恢复 | `packages/coding-agent/src/session/turn-recovery.ts` |
