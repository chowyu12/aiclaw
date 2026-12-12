use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::Protocol;

pub(super) const MAX_CALLS: usize = 16;
pub(super) const MAX_ARGUMENT_BYTES: usize = 64 * 1024;
const INVALID_CALL: &str = "模型返回的工具调用不完整或超出限制";

#[derive(Default, Deserialize, Serialize)]
pub(crate) struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

impl ToolCall {
    pub(super) fn response(item: &Value) -> Result<Self, String> {
        Ok(Self {
            id: item["call_id"].as_str().ok_or(INVALID_CALL)?.into(),
            name: item["name"].as_str().ok_or(INVALID_CALL)?.into(),
            arguments: item["arguments"].as_str().ok_or(INVALID_CALL)?.into(),
        })
    }
}

#[derive(Default)]
pub(crate) struct Round {
    pub normal_stop: bool,
    pub calls: Vec<ToolCall>,
    pub output: Vec<Value>,
}

#[derive(Default)]
pub(super) struct ChatCalls {
    pending: BTreeMap<u64, ToolCall>,
    tool_finish: bool,
    normal_stop: bool,
}

impl ChatCalls {
    pub(super) fn apply(
        &mut self,
        event: &Value,
        mut delta: impl FnMut(&str),
    ) -> Result<bool, String> {
        if !event["error"].is_null() {
            return Err("模型服务报告错误".into());
        }
        let choice = &event["choices"][0];
        for call in choice["delta"]["tool_calls"]
            .as_array()
            .into_iter()
            .flatten()
        {
            let index = call["index"]
                .as_u64()
                .filter(|index| *index < MAX_CALLS as u64)
                .ok_or(INVALID_CALL)?;
            if call["type"].as_str().is_some_and(|kind| kind != "function") {
                return Err(INVALID_CALL.into());
            }
            let slot = self.pending.entry(index).or_default();
            if let Some(id) = call["id"].as_str() {
                if !slot.id.is_empty() && slot.id != id {
                    return Err(INVALID_CALL.into());
                }
                slot.id = id.into();
            }
            if let Some(name) = call["function"]["name"].as_str() {
                slot.name.push_str(name);
            }
            if let Some(arguments) = call["function"]["arguments"].as_str() {
                slot.arguments.push_str(arguments);
            }
            if slot.id.len() > 256
                || slot.name.len() > 128
                || slot.arguments.len() > MAX_ARGUMENT_BYTES
            {
                return Err(INVALID_CALL.into());
            }
        }
        if let Some(text) = choice["delta"]["content"].as_str() {
            delta(text);
        }
        if let Some(reason) = choice["finish_reason"].as_str() {
            self.tool_finish |= reason == "tool_calls";
            self.normal_stop = reason == "stop";
            return Ok(true);
        }
        Ok(false)
    }

    pub(super) fn finish(self, mut round: Round) -> Result<Round, String> {
        if self.tool_finish == self.pending.is_empty() {
            return Err(INVALID_CALL.into());
        }
        if self.tool_finish {
            round.calls = self.pending.into_values().collect();
            validate(&round.calls)?;
        }
        round.normal_stop = self.normal_stop;
        Ok(round)
    }
}

pub(super) fn validate(calls: &[ToolCall]) -> Result<(), String> {
    let mut ids = HashSet::new();
    if calls.len() > MAX_CALLS
        || calls.iter().any(|call| {
            call.id.is_empty()
                || call.id.len() > 256
                || call.name.is_empty()
                || call.name.len() > 128
                || call.arguments.len() > MAX_ARGUMENT_BYTES
                || !ids.insert(&call.id)
        })
    {
        return Err(INVALID_CALL.into());
    }
    Ok(())
}

pub(super) fn definition(protocol: Protocol, mut definition: Value) -> Value {
    if protocol == Protocol::Responses {
        definition["type"] = json!("function");
        definition["strict"] = json!(false);
        definition
    } else {
        json!({"type":"function","function":definition})
    }
}

pub(super) fn replayable<'a>(state: &'a Value, scope: &Value) -> Option<&'a [Value]> {
    if state["providerId"].as_i64().unwrap_or_default()
        != scope["providerId"].as_i64().unwrap_or_default()
        || ["protocol", "baseUrl", "model"]
            .iter()
            .any(|key| state[key] != scope[key])
    {
        return None;
    }
    state["output"].as_array().map(Vec::as_slice)
}

pub(super) fn append_calls(
    input: &mut Vec<Value>,
    protocol: Protocol,
    text: &str,
    calls: &[ToolCall],
    native: Option<&[Value]>,
) {
    if protocol == Protocol::Responses {
        if let Some(output) = native.filter(|output| !output.is_empty()) {
            input.extend_from_slice(output);
            return;
        }
        if !text.is_empty() {
            input.push(json!({"role":"assistant","content":text}));
        }
        input.extend(calls.iter().map(|call| json!({"type":"function_call","call_id":call.id,"name":call.name,"arguments":call.arguments})));
    } else if calls.is_empty() {
        input.push(json!({"role":"assistant","content":text}));
    } else {
        let calls: Vec<_> = calls.iter().map(|call| json!({"id":call.id,"type":"function","function":{"name":call.name,"arguments":call.arguments}})).collect();
        input.push(json!({"role":"assistant","content":(!text.is_empty()).then_some(text),"tool_calls":calls}));
    }
}

pub(super) fn output(protocol: Protocol, id: &str, text: &str) -> Value {
    if protocol == Protocol::Responses {
        json!({"type":"function_call_output","call_id":id,"output":text})
    } else {
        json!({"role":"tool","tool_call_id":id,"content":text})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incomplete_tool_stream_is_rejected_without_an_explicit_tool_finish() {
        let mut calls = ChatCalls::default();
        calls
            .apply(
                &json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_a",
            "function":{"name":"current_time","arguments":"{}"}}]}}]}),
                |_| {},
            )
            .unwrap();
        assert!(calls.finish(Round::default()).is_err());
    }
}
