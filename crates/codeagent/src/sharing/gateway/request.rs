use super::Fault;
use serde::Serialize;
use serde_json::Value;

const OUTPUT_LIMIT: u64 = 49_152;
const FORWARDED: &[&str] = &["tools", "tool_choice", "temperature", "top_p"];
const LOCAL: &[&str] = &[
    "model",
    "messages",
    "max_tokens",
    "max_completion_tokens",
    "thinking",
    "reasoning_effort",
    "n",
    "stream",
    "stream_options",
    "store",
];

#[derive(Serialize)]
pub(super) struct Request<'a> {
    model: &'a str,
    messages: &'a Value,
    stream: bool,
    stream_options: StreamOptions,
    store: bool,
    max_tokens: u64,
    thinking: Thinking,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<&'a str>,
    tool_stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<&'a Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<&'a Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<&'a Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_p: Option<&'a Value>,
}

#[derive(Serialize)]
struct StreamOptions {
    include_usage: bool,
}

#[derive(Serialize)]
struct Thinking {
    #[serde(rename = "type")]
    kind: &'static str,
}

// 只在中心入口规范化一次，模型匹配、重试和回包使用同一 ID。工具的 JSON Schema
// 和参数内的 null 有含义，不能递归删除；未知选项即使为空也必须拒绝。
pub(super) fn normalize(body: &mut Value) -> Result<(), Fault> {
    let obj = body.as_object_mut().ok_or(Fault::Invalid)?;
    obj.retain(|key, value| {
        !value.is_null() || !(LOCAL.contains(&key.as_str()) || FORWARDED.contains(&key.as_str()))
    });
    if let Some(Value::String(model)) = obj.get_mut("model") {
        if model.starts_with("codeagent/") {
            model.drain(.."codeagent/".len());
        }
    }
    if let Some(Value::Array(messages)) = obj.get_mut("messages") {
        for message in messages {
            if let Some(fields) = message.as_object_mut() {
                if fields.get("name").is_some_and(Value::is_null) {
                    fields.remove("name");
                }
                if fields.get("role").is_some_and(|role| role == "assistant")
                    && fields.get("tool_calls").is_some_and(|calls| {
                        calls.is_null() || calls.as_array().is_some_and(Vec::is_empty)
                    })
                {
                    fields.remove("tool_calls");
                }
            }
        }
    }
    Ok(())
}

pub(super) fn build(body: &Value) -> Result<Request<'_>, Fault> {
    let obj = body.as_object().ok_or(Fault::Invalid)?;
    let model = obj
        .get("model")
        .and_then(Value::as_str)
        .ok_or(Fault::Invalid)?;
    let messages = obj.get("messages").ok_or(Fault::Invalid)?;
    if model.is_empty()
        || model.starts_with("codeagent/")
        || obj
            .keys()
            .any(|key| !LOCAL.contains(&key.as_str()) && !FORWARDED.contains(&key.as_str()))
        || !messages
            .as_array()
            .is_some_and(|items| !items.is_empty() && items.iter().all(message))
        || obj.get("n").is_some_and(|n| n.as_u64() != Some(1))
        || !obj.get("stream").is_none_or(Value::is_boolean)
        || obj.get("store").is_some_and(|v| v.as_bool() != Some(false))
        || !obj.get("stream_options").is_none_or(|v| {
            fields(v, &["include_usage"]) && v.get("include_usage").is_none_or(Value::is_boolean)
        })
        || !obj
            .get("tools")
            .is_none_or(|v| v.as_array().is_some_and(|a| a.iter().all(tool)))
        || !obj.get("tool_choice").is_none_or(tool_choice)
        || !obj.get("temperature").is_none_or(|v| in_range(v, 2.0))
        || !obj.get("top_p").is_none_or(|v| in_range(v, 1.0))
    {
        return Err(Fault::Invalid);
    }
    let max_tokens = match (obj.get("max_tokens"), obj.get("max_completion_tokens")) {
        (Some(_), Some(_)) => return Err(Fault::Invalid),
        (None, None) => OUTPUT_LIMIT,
        (Some(value), None) | (None, Some(value)) => value
            .as_u64()
            .filter(|n| *n > 0)
            .ok_or(Fault::Invalid)?
            .min(OUTPUT_LIMIT),
    };
    let reasoning_effort = effort(body)?;
    Ok(Request {
        model,
        messages,
        stream: true,
        stream_options: StreamOptions {
            include_usage: true,
        },
        store: false,
        max_tokens,
        thinking: Thinking {
            kind: if reasoning_effort.is_some() {
                "enabled"
            } else {
                "disabled"
            },
        },
        reasoning_effort,
        tool_stream: true,
        tools: obj.get("tools"),
        tool_choice: obj.get("tool_choice"),
        temperature: obj.get("temperature"),
        top_p: obj.get("top_p"),
    })
}

fn effort(body: &Value) -> Result<Option<&str>, Fault> {
    let effort = body
        .get("reasoning_effort")
        .map(|v| match v.as_str() {
            Some(s @ ("low" | "high" | "max")) => Ok(s),
            _ => Err(Fault::Invalid),
        })
        .transpose()?;
    match body.get("thinking") {
        None => Ok(effort),
        Some(v) if fields(v, &["type"]) => match v["type"].as_str() {
            Some("enabled") => Ok(Some(effort.unwrap_or("high"))),
            Some("disabled") if effort.is_none() => Ok(None),
            _ => Err(Fault::Invalid),
        },
        Some(_) => Err(Fault::Invalid),
    }
}

fn in_range(value: &Value, max: f64) -> bool {
    value.as_f64().is_some_and(|n| (0.0..=max).contains(&n))
}

fn fields(value: &Value, allowed: &[&str]) -> bool {
    value
        .as_object()
        .is_some_and(|obj| obj.keys().all(|k| allowed.contains(&k.as_str())))
}

fn named(value: &Value) -> bool {
    value.as_str().is_some_and(|name| !name.is_empty())
}

fn content(value: &Value) -> bool {
    value.is_string()
        || value.as_array().is_some_and(|parts| {
            !parts.is_empty()
                && parts.iter().all(|part| {
                    fields(part, &["type", "text"])
                        && part["type"] == "text"
                        && part["text"].is_string()
                })
        })
}

fn message(value: &Value) -> bool {
    let role = value["role"].as_str().unwrap_or_default();
    let common = value.get("name").is_none_or(named);
    let text = value.get("content").is_some_and(content);
    common
        && match role {
            "system" | "user" => fields(value, &["role", "content", "name"]) && text,
            "assistant" => {
                let calls = value.get("tool_calls");
                fields(
                    value,
                    &[
                        "role",
                        "content",
                        "name",
                        "reasoning_content",
                        "tool_calls",
                        "refusal",
                    ],
                ) && value
                    .get("reasoning_content")
                    .is_none_or(|v| v.is_string() || v.is_null())
                    && value
                        .get("refusal")
                        .is_none_or(|v| v.is_string() || v.is_null())
                    && calls.is_none_or(|v| {
                        v.as_array()
                            .is_some_and(|a| !a.is_empty() && a.iter().all(history_call))
                    })
                    && (text
                        || (value.get("content").is_none_or(Value::is_null)
                            && (calls.is_some()
                                || value["refusal"].is_string()
                                || value["reasoning_content"].is_string())))
            }
            "tool" => {
                fields(value, &["role", "content", "tool_call_id", "name"])
                    && text
                    && named(&value["tool_call_id"])
            }
            _ => false,
        }
}

fn history_call(value: &Value) -> bool {
    fields(value, &["id", "type", "function"])
        && named(&value["id"])
        && value["type"] == "function"
        && fields(&value["function"], &["name", "arguments"])
        && named(&value["function"]["name"])
        && value["function"]["arguments"].is_string()
}

fn tool(value: &Value) -> bool {
    let function = &value["function"];
    fields(value, &["type", "function"])
        && value["type"] == "function"
        && fields(function, &["name", "description", "parameters", "strict"])
        && named(&function["name"])
        && function.get("description").is_none_or(Value::is_string)
        && function.get("parameters").is_none_or(Value::is_object)
        && function.get("strict").is_none_or(Value::is_boolean)
}

fn tool_choice(value: &Value) -> bool {
    match value.as_str() {
        Some("auto" | "none" | "required") => true,
        Some(_) => false,
        None => {
            fields(value, &["type", "function"])
                && value["type"] == "function"
                && fields(&value["function"], &["name"])
                && named(&value["function"]["name"])
        }
    }
}
