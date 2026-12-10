use std::collections::{BTreeMap, HashMap};

use serde_json::{Value, json};

use super::{Message, Protocol, Round, ToolCall, tool_calls};

const MAX_NATIVE_OUTPUT_BYTES: usize = 16 * 1024 * 1024;
const MAX_ANTHROPIC_BLOCKS: usize = 2048;
const ANTHROPIC_INCOMPLETE: &str = "Anthropic 模型数据流不完整";
const GEMINI_INCOMPLETE: &str = "Gemini 模型数据流不完整";
const GEMINI_LOCAL_ID_PREFIX: &str = "gemini_call_";

pub(super) fn encode(
    protocol: Protocol,
    model: &Value,
    messages: Vec<Message<'_>>,
    effort: Option<&str>,
    tools: Vec<Value>,
    scope: &Value,
) -> Result<Value, String> {
    let anthropic = protocol == Protocol::Anthropic;
    let mut system = Vec::new();
    let mut turns: Vec<Value> = Vec::new();
    let mut pending = HashMap::new();
    for message in messages {
        let (role, blocks) = match message {
            Message::Text { role, text, images } => {
                if !pending.is_empty() {
                    return Err("会话缺少工具结果".into());
                }
                let mut blocks = text_parts(protocol, text);
                blocks.extend(images.into_iter().map(|image| image.wire(protocol)));
                (role, blocks)
            }
            Message::Calls { text, calls, state } => {
                if !pending.is_empty() {
                    return Err("会话缺少工具结果".into());
                }
                tool_calls::validate(&calls)?;
                let blocks = if let Some(raw) =
                    tool_calls::replayable(state, scope).filter(|raw| !raw.is_empty())
                {
                    raw.to_vec()
                } else {
                    let mut parts = text_parts(protocol, text);
                    for call in &calls {
                        parts.push(call_part(protocol, call)?);
                    }
                    parts
                };
                pending.extend(calls.into_iter().map(|call| (call.id, call.name)));
                ("assistant", blocks)
            }
            Message::Result {
                call_id,
                text,
                failed,
            } => {
                let name = pending
                    .remove(call_id)
                    .ok_or("会话工具结果找不到对应调用")?;
                (
                    "user",
                    vec![result_part(protocol, call_id, &name, text, failed)],
                )
            }
        };
        if role == "system" {
            system.extend(blocks);
        } else {
            merge_parts(protocol, &mut turns, role, blocks);
        }
    }

    let temperature = model["temperature"].as_f64().filter(|value| *value != 0.0);
    let max = model["maxTokens"].as_u64().filter(|value| *value > 0);
    if anthropic {
        let mut request = json!({
            "model":model["model"], "messages":turns, "stream":true,
            "max_tokens":max.unwrap_or(8192)
        });
        if !system.is_empty() {
            request["system"] = json!(system);
        }
        if !tools.is_empty() {
            request["tools"] = json!(
                tools
                    .into_iter()
                    .map(|tool| json!({"name":tool["name"],
                "description":tool["description"],"input_schema":tool["parameters"]}))
                    .collect::<Vec<_>>()
            );
        }
        if let Some(temperature) = temperature {
            request["temperature"] = json!(temperature);
        }
        match effort {
            Some("none") => request["thinking"] = json!({"type":"disabled"}),
            Some(effort) => {
                request["thinking"] = json!({"type":"adaptive"});
                request["output_config"] = json!({"effort":effort});
            }
            None => {}
        }
        Ok(request)
    } else {
        let mut request = json!({"contents": turns});
        if !system.is_empty() {
            request["systemInstruction"] = json!({"parts":system});
        }
        if !tools.is_empty() {
            let declarations: Vec<_> = tools
                .into_iter()
                .map(|tool| {
                    json!({"name":tool["name"],
                "description":tool["description"],"parametersJsonSchema":tool["parameters"]})
                })
                .collect();
            request["tools"] = json!([{"functionDeclarations":declarations}]);
        }
        if let Some(temperature) = temperature {
            request["generationConfig"]["temperature"] = json!(temperature);
        }
        if let Some(max) = max {
            request["generationConfig"]["maxOutputTokens"] = json!(max);
        }
        match effort {
            Some("none") => {
                request["generationConfig"]["thinkingConfig"] = json!({"thinkingBudget":0})
            }
            Some(effort) => {
                request["generationConfig"]["thinkingConfig"] =
                    json!({"thinkingLevel":effort.to_ascii_uppercase()})
            }
            None => {}
        }
        Ok(request)
    }
}

fn text_parts(protocol: Protocol, text: &str) -> Vec<Value> {
    if text.is_empty() {
        return Vec::new();
    }
    vec![if protocol == Protocol::Anthropic {
        json!({"type":"text","text":text})
    } else {
        json!({"text":text})
    }]
}

fn merge_parts(protocol: Protocol, turns: &mut Vec<Value>, role: &str, parts: Vec<Value>) {
    if parts.is_empty() {
        return;
    }
    let key = if protocol == Protocol::Anthropic {
        "content"
    } else {
        "parts"
    };
    let role = if protocol == Protocol::Gemini && role == "assistant" {
        "model"
    } else {
        role
    };
    if let Some(previous) = turns.last_mut().filter(|turn| turn["role"] == role) {
        previous[key]
            .as_array_mut()
            .expect("native content parts")
            .extend(parts);
    } else {
        turns.push(json!({"role":role,key:parts}));
    }
}

fn call_part(protocol: Protocol, call: &ToolCall) -> Result<Value, String> {
    let args = serde_json::from_str::<Value>(&call.arguments)
        .ok()
        .filter(Value::is_object)
        .ok_or("历史工具参数应为 JSON 对象")?;
    if protocol == Protocol::Anthropic {
        Ok(json!({"type":"tool_use","id":call.id,"name":call.name,"input":args}))
    } else {
        let mut function = json!({"name":call.name,"args":args});
        if !call.id.starts_with(GEMINI_LOCAL_ID_PREFIX) {
            function["id"] = json!(call.id);
        }
        Ok(json!({"functionCall":function}))
    }
}

fn result_part(protocol: Protocol, id: &str, name: &str, text: &str, failed: bool) -> Value {
    if protocol == Protocol::Anthropic {
        json!({"type":"tool_result","tool_use_id":id,"content":text,"is_error":failed})
    } else {
        let result_key = if failed { "error" } else { "result" };
        let mut response = json!({"name":name,"response":{result_key:text}});
        if !id.starts_with(GEMINI_LOCAL_ID_PREFIX) {
            response["id"] = json!(id);
        }
        json!({"functionResponse":response})
    }
}

pub(super) fn append_round(
    protocol: Protocol,
    body: &mut Value,
    round: &Round,
    results: &[String],
) {
    let field = if protocol == Protocol::Anthropic {
        "messages"
    } else {
        "contents"
    };
    let turns = body[field].as_array_mut().expect("native input");
    merge_parts(protocol, turns, "assistant", round.output.clone());
    let parts = round
        .calls
        .iter()
        .zip(results)
        .map(|(call, result)| {
            result_part(
                protocol,
                &call.id,
                &call.name,
                result,
                result.starts_with("错误："),
            )
        })
        .collect();
    merge_parts(protocol, turns, "user", parts);
}

#[derive(Default)]
pub(super) struct AnthropicStream {
    started: bool,
    blocks: BTreeMap<u64, AnthropicBlock>,
    stop_reason: Option<String>,
    output_bytes: usize,
}

struct AnthropicBlock {
    value: Value,
    partial_input: String,
    complete: bool,
}

impl AnthropicStream {
    pub(super) fn apply(
        &mut self,
        event: &Value,
        mut delta: impl FnMut(&str),
        round: &mut Round,
    ) -> Result<bool, String> {
        match event["type"].as_str().unwrap_or("") {
            "error" => return Err("Anthropic 模型服务报告错误".into()),
            "message_start" if !self.started => self.started = true,
            "message_start" => return Err(ANTHROPIC_INCOMPLETE.into()),
            "content_block_start" => {
                let index = event["index"].as_u64().ok_or(ANTHROPIC_INCOMPLETE)?;
                let block = &event["content_block"];
                if !self.started
                    || self.stop_reason.is_some()
                    || self.blocks.contains_key(&index)
                    || self.blocks.len() >= MAX_ANTHROPIC_BLOCKS
                {
                    return Err(ANTHROPIC_INCOMPLETE.into());
                }
                match block["type"].as_str() {
                    Some("text") => delta(block["text"].as_str().ok_or(ANTHROPIC_INCOMPLETE)?),
                    Some("thinking" | "redacted_thinking" | "tool_use") => {}
                    _ => return Err("Anthropic 返回了无法处理的内容块".into()),
                }
                self.output_bytes = add_bytes(self.output_bytes, block.to_string().len())?;
                self.blocks.insert(
                    index,
                    AnthropicBlock {
                        value: block.clone(),
                        partial_input: String::new(),
                        complete: false,
                    },
                );
            }
            "content_block_delta" => {
                let block = open_block(&mut self.blocks, event)?;
                let change = &event["delta"];
                let kind = block.value["type"].as_str();
                if kind == Some("tool_use") && change["type"] == "input_json_delta" {
                    let part = change["partial_json"]
                        .as_str()
                        .ok_or(ANTHROPIC_INCOMPLETE)?;
                    if block.partial_input.len() + part.len() > tool_calls::MAX_ARGUMENT_BYTES {
                        return Err("工具参数超过大小限制".into());
                    }
                    self.output_bytes = add_bytes(self.output_bytes, part.len())?;
                    block.partial_input.push_str(part);
                } else {
                    let field = match (kind, change["type"].as_str()) {
                        (Some("text"), Some("text_delta")) => "text",
                        (Some("thinking"), Some("thinking_delta")) => "thinking",
                        (Some("thinking"), Some("signature_delta")) => "signature",
                        _ => return Err(ANTHROPIC_INCOMPLETE.into()),
                    };
                    let part = change[field].as_str().ok_or(ANTHROPIC_INCOMPLETE)?;
                    self.output_bytes = add_bytes(self.output_bytes, part.len())?;
                    let entry = &mut block.value[field];
                    if let Value::String(content) = entry {
                        content.push_str(part);
                    } else {
                        *entry = json!(part);
                    }
                    if field == "text" {
                        delta(part);
                    }
                }
            }
            "content_block_stop" => {
                let block = open_block(&mut self.blocks, event)?;
                if !block.partial_input.is_empty() {
                    block.value["input"] = serde_json::from_str(&block.partial_input)
                        .map_err(|_| ANTHROPIC_INCOMPLETE)?;
                }
                block.complete = true;
            }
            "message_delta" if self.started && self.blocks.values().all(|block| block.complete) => {
                if let Some(reason) = event["delta"]["stop_reason"].as_str() {
                    self.stop_reason = Some(reason.into());
                }
            }
            "message_delta" => return Err(ANTHROPIC_INCOMPLETE.into()),
            "message_stop" => {
                let stop_reason = self.stop_reason.as_deref().ok_or(ANTHROPIC_INCOMPLETE)?;
                if !self.started
                    || self.blocks.values().any(|block| !block.complete)
                    || !matches!(
                        stop_reason,
                        "tool_use" | "end_turn" | "stop_sequence" | "refusal"
                    )
                {
                    return Err(ANTHROPIC_INCOMPLETE.into());
                }
                for block in std::mem::take(&mut self.blocks).into_values() {
                    if block.value["type"] == "tool_use" {
                        let args = block
                            .value
                            .get("input")
                            .filter(|input| input.is_object())
                            .ok_or(ANTHROPIC_INCOMPLETE)?;
                        round.calls.push(ToolCall {
                            id: block.value["id"]
                                .as_str()
                                .ok_or(ANTHROPIC_INCOMPLETE)?
                                .into(),
                            name: block.value["name"]
                                .as_str()
                                .ok_or(ANTHROPIC_INCOMPLETE)?
                                .into(),
                            arguments: args.to_string(),
                        });
                    }
                    round.output.push(block.value);
                }
                if (stop_reason == "tool_use") == round.calls.is_empty() {
                    return Err(ANTHROPIC_INCOMPLETE.into());
                }
                tool_calls::validate(&round.calls)?;
                return Ok(true);
            }
            _ => {}
        }
        Ok(false)
    }
}

fn open_block<'a>(
    blocks: &'a mut BTreeMap<u64, AnthropicBlock>,
    event: &Value,
) -> Result<&'a mut AnthropicBlock, String> {
    let index = event["index"].as_u64().ok_or(ANTHROPIC_INCOMPLETE)?;
    blocks
        .get_mut(&index)
        .filter(|block| !block.complete)
        .ok_or_else(|| ANTHROPIC_INCOMPLETE.into())
}

#[derive(Default)]
pub(super) struct GeminiStream {
    output_bytes: usize,
}

impl GeminiStream {
    pub(super) fn apply(
        &mut self,
        event: &Value,
        mut delta: impl FnMut(&str),
        round: &mut Round,
    ) -> Result<bool, String> {
        if !event["error"].is_null() {
            return Err("Gemini 模型服务报告错误".into());
        }
        if event["promptFeedback"]["blockReason"]
            .as_str()
            .is_some_and(|reason| !reason.is_empty() && reason != "BLOCK_REASON_UNSPECIFIED")
        {
            return Err("Gemini 模型服务拒绝了请求".into());
        }
        for candidate in event["candidates"].as_array().into_iter().flatten() {
            if candidate["index"].as_u64().unwrap_or(0) != 0 {
                continue;
            }
            for part in candidate["content"]["parts"]
                .as_array()
                .into_iter()
                .flatten()
            {
                if !part.is_object() {
                    return Err(GEMINI_INCOMPLETE.into());
                }
                self.output_bytes = add_bytes(self.output_bytes, part.to_string().len())?;
                if let Some(function) = part.get("functionCall") {
                    if round.calls.len() >= tool_calls::MAX_CALLS
                        || function["willContinue"] == true
                        || function.get("partialArgs").is_some_and(|args| {
                            !args.is_null() && !args.as_array().is_some_and(Vec::is_empty)
                        })
                    {
                        return Err(GEMINI_INCOMPLETE.into());
                    }
                    let args = match function.get("args") {
                        Some(args) if args.is_object() => args.to_string(),
                        None => "{}".into(),
                        _ => return Err(GEMINI_INCOMPLETE.into()),
                    };
                    let id = function["id"]
                        .as_str()
                        .filter(|id| !id.is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| {
                            format!("{GEMINI_LOCAL_ID_PREFIX}{}", uuid::Uuid::new_v4().simple())
                        });
                    round.calls.push(ToolCall {
                        id,
                        name: function["name"].as_str().ok_or(GEMINI_INCOMPLETE)?.into(),
                        arguments: args,
                    });
                }
                if part["thought"] != true
                    && let Some(text) = part["text"].as_str()
                {
                    delta(text);
                }
                // Signatures may belong to any part, including a part with no displayed text.
                round.output.push(part.clone());
            }
            match candidate["finishReason"].as_str() {
                Some("STOP") => {
                    tool_calls::validate(&round.calls)?;
                    return Ok(true);
                }
                Some(reason) if !reason.is_empty() && reason != "FINISH_REASON_UNSPECIFIED" => {
                    return Err("Gemini 模型数据流未正常结束，已保留部分回答".into());
                }
                _ => {}
            }
        }
        Ok(false)
    }
}

fn add_bytes(previous: usize, extra: usize) -> Result<usize, String> {
    let size = previous.saturating_add(extra);
    if size > MAX_NATIVE_OUTPUT_BYTES {
        return Err("模型原生输出超过大小限制".into());
    }
    Ok(size)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anthropic_does_not_accept_a_truncated_tool_round() {
        let mut stream = AnthropicStream::default();
        let mut round = Round::default();
        for event in [
            json!({"type":"message_start"}),
            json!({"type":"content_block_start","index":0,"content_block":{
                "type":"tool_use","id":"call_a","name":"current_time","input":{}}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"max_tokens"}}),
        ] {
            assert!(!stream.apply(&event, |_| {}, &mut round).unwrap());
        }
        assert!(
            stream
                .apply(&json!({"type":"message_stop"}), |_| {}, &mut round)
                .is_err()
        );
        assert!(round.calls.is_empty());
    }

    #[test]
    fn gemini_rejects_tool_parts_with_unfinished_arguments() {
        let mut stream = GeminiStream::default();
        let mut round = Round::default();
        let event = json!({"candidates":[{"index":0,"content":{"parts":[{"functionCall":{
            "name":"read_file","willContinue":true,"partialArgs":[]}}]}}]});
        assert!(stream.apply(&event, |_| {}, &mut round).is_err());
        assert!(round.calls.is_empty());
    }
}
