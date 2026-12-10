use std::collections::HashMap;

use serde_json::{Value, json};

use super::{Message, Protocol};

pub(super) fn encode(
    protocol: Protocol,
    model: &Value,
    messages: Vec<Message<'_>>,
    effort: Option<&str>,
) -> Value {
    let anthropic = protocol == Protocol::Anthropic;
    let mut system = Vec::new();
    let mut turns: Vec<Value> = Vec::new();
    let parts_key = if anthropic { "content" } else { "parts" };
    for message in messages {
        let Message::Text { role, text, images } = message else {
            unreachable!("native text history was validated")
        };
        let mut blocks = Vec::new();
        if !text.is_empty() {
            blocks.push(if anthropic {
                json!({"type":"text","text":text})
            } else {
                json!({"text":text})
            });
        }
        blocks.extend(images.into_iter().map(|image| image.wire(protocol)));
        if blocks.is_empty() {
            continue;
        }
        if role == "system" {
            system.extend(blocks);
            continue;
        }
        let role = if !anthropic && role == "assistant" {
            "model"
        } else {
            role
        };
        if let Some(previous) = turns.last_mut().filter(|entry| entry["role"] == role) {
            previous[parts_key]
                .as_array_mut()
                .expect("native content parts")
                .extend(blocks);
        } else {
            turns.push(json!({"role":role, parts_key:blocks}));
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
        request
    } else {
        let mut request = json!({"contents": turns});
        if !system.is_empty() {
            request["systemInstruction"] = json!({"parts":system});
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
        request
    }
}

#[derive(Default)]
pub(super) struct AnthropicStream {
    started: bool,
    open_blocks: HashMap<u64, bool>,
    stop_reason: String,
}

impl AnthropicStream {
    pub(super) fn apply(
        &mut self,
        event: &Value,
        mut delta: impl FnMut(&str),
    ) -> Result<bool, String> {
        let incomplete = || "Anthropic 模型数据流不完整".to_owned();
        match event["type"].as_str().unwrap_or("") {
            "error" => return Err("Anthropic 模型服务报告错误".into()),
            "message_start" => {
                if self.started {
                    return Err(incomplete());
                }
                self.started = true;
            }
            "content_block_start" => {
                let index = event["index"].as_u64().ok_or_else(incomplete)?;
                let block = &event["content_block"];
                let text = match block["type"].as_str() {
                    Some("text") => true,
                    Some("thinking" | "redacted_thinking") => false,
                    Some("tool_use" | "server_tool_use") => {
                        return Err(super::TOOLS_UNAVAILABLE.into());
                    }
                    _ => return Err(incomplete()),
                };
                if !self.started
                    || !self.stop_reason.is_empty()
                    || self.open_blocks.insert(index, text).is_some()
                {
                    return Err(incomplete());
                }
                if text && let Some(content) = block["text"].as_str() {
                    delta(content);
                }
            }
            "content_block_delta" => {
                let index = event["index"].as_u64().ok_or_else(incomplete)?;
                let text_block = self.open_blocks.get(&index).ok_or_else(incomplete)?;
                match event["delta"]["type"].as_str() {
                    Some("text_delta") if *text_block => {
                        delta(event["delta"]["text"].as_str().ok_or_else(incomplete)?);
                    }
                    Some("thinking_delta" | "signature_delta") if !*text_block => {}
                    Some("input_json_delta") => return Err(super::TOOLS_UNAVAILABLE.into()),
                    _ => return Err(incomplete()),
                }
            }
            "content_block_stop" => {
                let index = event["index"].as_u64().ok_or_else(incomplete)?;
                if self.open_blocks.remove(&index).is_none() {
                    return Err(incomplete());
                }
            }
            "message_delta" => {
                if !self.started {
                    return Err(incomplete());
                }
                if let Some(reason) = event["delta"]["stop_reason"].as_str() {
                    self.stop_reason = reason.into();
                }
            }
            "message_stop" => {
                if self.stop_reason == "tool_use" {
                    return Err(super::TOOLS_UNAVAILABLE.into());
                }
                if !self.started
                    || !self.open_blocks.is_empty()
                    || !matches!(
                        self.stop_reason.as_str(),
                        "end_turn" | "stop_sequence" | "refusal"
                    )
                {
                    return Err(incomplete());
                }
                return Ok(true);
            }
            _ => {}
        }
        Ok(false)
    }
}

pub(super) fn apply_gemini(event: &Value, mut delta: impl FnMut(&str)) -> Result<bool, String> {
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
            if !part["functionCall"].is_null() {
                return Err(super::TOOLS_UNAVAILABLE.into());
            }
            if part["thought"] != true
                && let Some(text) = part["text"].as_str()
            {
                delta(text);
            }
        }
        match candidate["finishReason"].as_str() {
            Some("STOP") => return Ok(true),
            Some(reason) if !reason.is_empty() && reason != "FINISH_REASON_UNSPECIFIED" => {
                return Err("Gemini 模型数据流未正常结束，已保留部分回答".into());
            }
            _ => {}
        }
    }
    Ok(false)
}
