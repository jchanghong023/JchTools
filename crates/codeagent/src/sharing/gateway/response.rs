use std::collections::BTreeMap;

use serde_json::{json, Map, Value};
use uuid::Uuid;

use super::{Fault, Totals};

pub(super) fn usage(value: &Value) -> Option<(Totals, Value)> {
    let input = value["prompt_tokens"].as_u64()?;
    let output = value["completion_tokens"].as_u64()?;
    let total = match value.get("total_tokens") {
        None | Some(Value::Null) => input.checked_add(output)?,
        Some(n) => n.as_u64()?,
    };
    let mut clean = json!({"prompt_tokens":input,"completion_tokens":output,"total_tokens":total});
    if let Some(n) = value["completion_tokens_details"]["reasoning_tokens"]
        .as_u64()
        .or_else(|| value["output_tokens_details"]["reasoning_tokens"].as_u64())
    {
        clean["completion_tokens_details"] = json!({"reasoning_tokens":n});
    }
    if let Some(n) = value["prompt_tokens_details"]["cached_tokens"].as_u64() {
        clean["prompt_tokens_details"] = json!({"cached_tokens":n});
    }
    Some((
        Totals {
            input,
            output,
            total,
        },
        clean,
    ))
}

fn select(value: &mut Value, allowed: &[&str]) -> Result<(), Fault> {
    value
        .as_object_mut()
        .ok_or(Fault::Broken)?
        .retain(|k, _| allowed.contains(&k.as_str()));
    Ok(())
}

fn text_field(value: &Value, name: &str) -> bool {
    value.get(name).is_none_or(|v| v.is_null() || v.is_string())
}

pub(super) fn choices(chunk: &mut Value) -> Result<bool, Fault> {
    select(chunk, &["choices", "created"])?;
    if chunk.get("created").is_some_and(|v| !v.is_u64()) {
        chunk
            .as_object_mut()
            .ok_or(Fault::Broken)?
            .remove("created");
    }
    let choices = chunk["choices"].as_array_mut().ok_or(Fault::Broken)?;
    for choice in &mut *choices {
        select(choice, &["index", "delta", "finish_reason"])?;
        if choice["index"].as_u64() != Some(0)
            || !choice.get("finish_reason").is_none_or(|v| {
                v.is_null()
                    || matches!(
                        v.as_str(),
                        Some("stop" | "length" | "tool_calls" | "content_filter")
                    )
            })
        {
            return Err(Fault::Broken);
        }
        if choice["delta"].is_null() && choice["finish_reason"].is_string() {
            choice["delta"] = json!({});
        }
        if choice.get("finish_reason").is_none() {
            choice["finish_reason"] = Value::Null;
        }
        let delta = &mut choice["delta"];
        select(
            delta,
            &[
                "role",
                "content",
                "reasoning_content",
                "refusal",
                "tool_calls",
            ],
        )?;
        if !delta
            .get("role")
            .is_none_or(|v| v.is_null() || v == "assistant")
            || !["content", "reasoning_content", "refusal"]
                .iter()
                .all(|key| text_field(delta, key))
        {
            return Err(Fault::Broken);
        }
        if let Some(calls) = delta.get_mut("tool_calls").filter(|v| !v.is_null()) {
            for call in calls.as_array_mut().ok_or(Fault::Broken)? {
                clean_tool(call)?;
            }
        }
    }
    match choices.len() {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(Fault::Broken),
    }
}

fn clean_tool(call: &mut Value) -> Result<(), Fault> {
    select(call, &["index", "id", "type", "function"])?;
    if !call["index"].is_u64()
        || !text_field(call, "id")
        || !call
            .get("type")
            .is_none_or(|v| v.is_null() || v == "function")
    {
        return Err(Fault::Broken);
    }
    if let Some(function) = call.get_mut("function").filter(|v| !v.is_null()) {
        select(function, &["name", "arguments"])?;
        if !text_field(function, "name") || !text_field(function, "arguments") {
            return Err(Fault::Broken);
        }
    }
    Ok(())
}

#[derive(Default)]
pub(super) struct ToolIdentities {
    calls: BTreeMap<u64, ToolIdentity>,
    required: bool,
}

#[derive(Default)]
struct ToolIdentity {
    id: bool,
    name: bool,
}

impl ToolIdentities {
    pub(super) fn observe(&mut self, chunk: &Value) -> Result<bool, Fault> {
        let choice = &chunk["choices"][0];
        self.required = choice["finish_reason"] == "tool_calls";
        let delta = &choice["delta"];
        let nonempty = |value: &Value| value.as_str().is_some_and(|text| !text.is_empty());
        let mut has_tokens = nonempty(&delta["content"]) || nonempty(&delta["reasoning_content"]);
        if let Some(tools) = delta["tool_calls"].as_array() {
            for tool in tools {
                let index = tool["index"].as_u64().ok_or(Fault::Broken)?;
                let id = nonempty(&tool["id"]);
                let name = nonempty(&tool["function"]["name"]);
                let identity = self.calls.entry(index).or_default();
                identity.id |= id;
                identity.name |= name;
                has_tokens |= id || name || nonempty(&tool["function"]["arguments"]);
            }
        }
        Ok(has_tokens)
    }

    pub(super) fn complete(&self) -> bool {
        (!self.required || !self.calls.is_empty())
            && self.calls.values().all(|tool| tool.id && tool.name)
    }
}

fn response_fields(fields: &mut Map<String, Value>, request: Uuid, model: &str, object: &str) {
    fields.insert("id".into(), json!(format!("chatcmpl-{request}")));
    fields.insert("model".into(), json!(model));
    fields.insert("object".into(), json!(object));
    fields
        .entry("created")
        .or_insert_with(|| json!(chrono::Utc::now().timestamp()));
}

#[derive(Clone, Copy)]
pub(in crate::sharing) struct ClientResponse<'a> {
    body: &'a Value,
    // None 表示聚合；流式请求单独决定是否展示用量，不影响节点上报。
    stream_usage: Option<bool>,
}

impl<'a> ClientResponse<'a> {
    pub(in crate::sharing) fn new(body: &'a Value) -> Self {
        Self {
            body,
            stream_usage: (body["stream"] == true)
                .then(|| body["stream_options"]["include_usage"] == true),
        }
    }

    pub(in crate::sharing) fn body(self) -> &'a Value {
        self.body
    }

    pub(in crate::sharing) fn streaming(self) -> bool {
        self.stream_usage.is_some()
    }

    pub(in crate::sharing) fn stream_chunk(
        self,
        mut chunk: Value,
        request: Option<Uuid>,
    ) -> Result<Option<Value>, Fault> {
        let include_usage = self.stream_usage == Some(true);
        let fields = chunk.as_object_mut().ok_or(Fault::Broken)?;
        let choices = fields.get("choices").and_then(Value::as_array).ok_or(Fault::Broken)?;
        if choices.is_empty() {
            if !include_usage || fields.get("usage").is_none_or(Value::is_null) {
                return Ok(None);
            }
        } else if include_usage {
            fields.insert("usage".into(), Value::Null);
        } else {
            fields.remove("usage");
        }
        // 内部恢复试探只消费正文，不生成客户端响应字段。
        if let Some(request) = request {
            let model = self.body["model"].as_str().unwrap_or_default();
            response_fields(fields, request, model, "chat.completion.chunk");
        }
        Ok(Some(chunk))
    }
}

#[derive(Default)]
pub(in crate::sharing) struct Aggregator {
    created: Option<u64>,
    choice: Choice,
    usage: Option<Value>,
}

#[derive(Default)]
struct Choice {
    text: Option<String>,
    reasoning: Option<String>,
    refusal: Option<String>,
    calls: BTreeMap<u64, Tool>,
    finish: Option<String>,
}

#[derive(Default)]
struct Tool {
    id: Option<String>,
    name: Option<String>,
    arguments: String,
}

fn append(target: &mut Option<String>, value: &Value) {
    if let Some(text) = value.as_str() {
        target.get_or_insert_with(String::new).push_str(text);
    }
}

impl Tool {
    fn finish(self) -> Result<Value, Fault> {
        let id = self.id.filter(|id| !id.is_empty()).ok_or(Fault::Broken)?;
        let name = self
            .name
            .filter(|name| !name.is_empty())
            .ok_or(Fault::Broken)?;
        let mut call = json!({"type":"function","function":{}});
        call["id"] = Value::String(id);
        call["function"]["name"] = Value::String(name);
        call["function"]["arguments"] = Value::String(self.arguments);
        Ok(call)
    }
}

impl Choice {
    fn push(&mut self, value: &Value) -> Result<(), Fault> {
        if value["index"].as_u64() != Some(0) || self.finish.is_some() {
            return Err(Fault::Broken);
        }
        let delta = &value["delta"];
        append(&mut self.text, &delta["content"]);
        append(&mut self.reasoning, &delta["reasoning_content"]);
        append(&mut self.refusal, &delta["refusal"]);
        if let Some(calls) = delta["tool_calls"].as_array() {
            for call in calls {
                let tool = self
                    .calls
                    .entry(call["index"].as_u64().ok_or(Fault::Broken)?)
                    .or_default();
                append(&mut tool.id, &call["id"]);
                append(&mut tool.name, &call["function"]["name"]);
                if let Some(fragment) = call["function"]["arguments"].as_str() {
                    tool.arguments.push_str(fragment);
                }
            }
        }
        self.finish = value["finish_reason"].as_str().map(str::to_owned);
        Ok(())
    }

    fn into_value(self, delta: bool) -> Result<Value, Fault> {
        let mut choice = json!({"index":0});
        if let Some(reason) = self.finish {
            choice["finish_reason"] = Value::String(reason);
        } else if !delta {
            return Err(Fault::Broken);
        }
        let mut message = if delta {
            json!({})
        } else {
            json!({"role":"assistant", "content":null})
        };
        for (field, text) in [
            ("content", self.text),
            ("reasoning_content", self.reasoning),
            ("refusal", self.refusal),
        ] {
            if let Some(text) = text {
                message[field] = Value::String(text);
            }
        }
        if !self.calls.is_empty() {
            let mut tools = Vec::with_capacity(self.calls.len());
            for (index, tool) in self.calls {
                let mut call = tool.finish()?;
                if delta {
                    call["index"] = Value::from(index);
                }
                tools.push(call);
            }
            message["tool_calls"] = Value::Array(tools);
        }
        choice[if delta { "delta" } else { "message" }] = message;
        Ok(choice)
    }
}

impl Aggregator {
    pub(in crate::sharing) fn push(&mut self, chunk: &Value) -> Result<(), Fault> {
        self.created = self.created.or_else(|| chunk["created"].as_u64());
        if let Some((_, usage)) = usage(&chunk["usage"]) {
            self.usage = Some(usage);
        }
        for choice in chunk["choices"].as_array().ok_or(Fault::Broken)? {
            self.choice.push(choice)?;
        }
        Ok(())
    }

    // 调度器只交付胜出尝试的合并增量；保留工具索引，最终消息再去掉索引。
    pub(in crate::sharing) fn into_chunk(self) -> Result<Value, Fault> {
        self.fields(true).map(Value::Object)
    }

    fn fields(self, delta: bool) -> Result<Map<String, Value>, Fault> {
        let mut fields = Map::new();
        if let Some(created) = self.created {
            fields.insert("created".into(), json!(created));
        }
        fields.insert("choices".into(), Value::Array(vec![self.choice.into_value(delta)?]));
        if let Some(usage) = self.usage {
            fields.insert("usage".into(), usage);
        }
        Ok(fields)
    }

    pub(in crate::sharing) fn finish(self, request: Uuid, model: &str) -> Result<Value, Fault> {
        let mut fields = self.fields(false)?;
        response_fields(&mut fields, request, model, "chat.completion");
        Ok(Value::Object(fields))
    }
}
