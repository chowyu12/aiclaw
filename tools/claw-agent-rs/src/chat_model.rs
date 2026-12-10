use std::time::Duration;

use serde_json::{Value, json};
use url::Url;

const MAX_EVENT_BYTES: usize = 4 * 1024 * 1024;

pub(crate) struct ChatModel {
    client: reqwest::Client,
    endpoint: Url,
    key: Option<String>,
    body: Value,
    protocol: Protocol,
}

#[derive(Clone, Copy, PartialEq)]
enum Protocol {
    ChatCompletions,
    Responses,
}

impl ChatModel {
    pub(crate) fn prepare(
        model: &Value,
        messages: Vec<Value>,
        key: Option<String>,
        allow_keyless: bool,
    ) -> Result<Self, String> {
        let protocol = match model["apiProtocol"].as_str().unwrap_or("") {
            "" | "chat-completions" => Protocol::ChatCompletions,
            "responses" => Protocol::Responses,
            protocol => return Err(format!("此 Rust 内核尚未接入模型协议 {protocol}")),
        };
        let base = model["baseUrl"]
            .as_str()
            .unwrap_or("")
            .trim()
            .trim_end_matches('/');
        let mut endpoint = Url::parse(base).map_err(|_| "模型端点未配置或地址无效")?;
        if !matches!(endpoint.scheme(), "http" | "https")
            || !endpoint.has_host()
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
        {
            return Err("模型端点必须是无凭据、查询参数和片段的 HTTP(S) 地址".into());
        }
        let path = endpoint.path().trim_end_matches('/');
        let suffix = match protocol {
            Protocol::ChatCompletions => "/chat/completions",
            Protocol::Responses => "/responses",
        };
        if !path.ends_with(suffix) {
            endpoint.set_path(&format!("{path}{suffix}"));
        }
        let key = key.filter(|key| !key.trim().is_empty());
        let private_endpoint = endpoint.host().is_some_and(|host| match host {
            url::Host::Domain(host) => host.eq_ignore_ascii_case("localhost"),
            url::Host::Ipv4(addr) => addr.is_loopback() || addr.is_private(),
            url::Host::Ipv6(addr) => addr
                .to_ipv4_mapped()
                .map_or(addr.is_loopback() || addr.is_unique_local(), |addr| {
                    addr.is_loopback() || addr.is_private()
                }),
        });
        if allow_keyless && endpoint.scheme() == "http" && !private_endpoint {
            return Err("本地模型服务需要 HTTPS、localhost 或私有 IP 地址".into());
        }
        if key.is_none() && !allow_keyless && !private_endpoint {
            return Err("模型 Key 未配置".into());
        }
        let mut body = match protocol {
            Protocol::ChatCompletions => {
                json!({"model":model["model"],"messages":messages,"stream":true})
            }
            Protocol::Responses => {
                json!({"model":model["model"],"input":messages,"stream":true,"store":false})
            }
        };
        if let Some(temperature) = model["temperature"].as_f64().filter(|value| *value != 0.0) {
            body["temperature"] = json!(temperature);
        }
        if let Some(max) = model["maxTokens"].as_u64().filter(|value| *value > 0) {
            let key = if protocol == Protocol::Responses {
                "max_output_tokens"
            } else {
                "max_tokens"
            };
            body[key] = json!(max);
        }
        let effort = model["reasoningEffort"].as_str().unwrap_or("");
        let explicit = model["reasoningExplicit"].as_bool().unwrap_or(false);
        if let Some(effort) = crate::reasoning::wire_effort(model, effort, explicit)? {
            match protocol {
                Protocol::Responses => body["reasoning"] = json!({"effort":effort}),
                Protocol::ChatCompletions => body["reasoning_effort"] = json!(effort),
            }
        }
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(600))
            .build()
            .map_err(|_| "无法初始化模型 HTTP 客户端")?;
        Ok(Self {
            client,
            endpoint,
            key,
            body,
            protocol,
        })
    }

    pub(crate) async fn stream(self, mut delta: impl FnMut(&str)) -> Result<(), String> {
        let mut request = self
            .client
            .post(self.endpoint)
            .header("Accept", "text/event-stream")
            .json(&self.body);
        if let Some(key) = self.key {
            request = request.bearer_auth(key);
        }
        let mut response = request.send().await.map_err(|_| "连接模型服务失败")?;
        if !response.status().is_success() {
            return Err(format!("模型服务返回 HTTP {}", response.status().as_u16()));
        }
        let mut pending = Vec::new();
        let mut data = Vec::new();
        let mut finished = false;
        let mut streamed_text = false;
        while let Some(chunk) = response.chunk().await.map_err(|_| "模型数据流读取失败")? {
            pending.extend_from_slice(&chunk);
            let mut consumed = 0;
            while let Some(offset) = pending[consumed..].iter().position(|byte| *byte == b'\n') {
                let end = consumed + offset;
                let line = pending[consumed..end]
                    .strip_suffix(b"\r")
                    .unwrap_or(&pending[consumed..end]);
                consumed = end + 1;
                if line.is_empty() {
                    if !data.is_empty() {
                        if data == b"[DONE]" {
                            return if self.protocol == Protocol::ChatCompletions || finished {
                                Ok(())
                            } else {
                                Err("Responses 模型数据流提前结束".into())
                            };
                        }
                        let had_text = streamed_text;
                        let emit = |text: &str| {
                            if !text.is_empty() {
                                streamed_text = true;
                                delta(text);
                            }
                        };
                        match self.protocol {
                            Protocol::ChatCompletions => finished |= handle_event(&data, emit)?,
                            Protocol::Responses => {
                                if handle_response(&data, had_text, emit)? {
                                    return Ok(());
                                }
                            }
                        }
                        data.clear();
                    }
                } else if let Some(part) = line.strip_prefix(b"data:") {
                    if !data.is_empty() {
                        data.push(b'\n');
                    }
                    data.extend_from_slice(part.strip_prefix(b" ").unwrap_or(part));
                }
                if data.len() > MAX_EVENT_BYTES {
                    return Err("模型事件超过大小限制".into());
                }
            }
            pending.drain(..consumed);
            if pending.len() > MAX_EVENT_BYTES {
                return Err("模型事件超过大小限制".into());
            }
        }
        if finished {
            Ok(())
        } else {
            Err("模型数据流提前结束".into())
        }
    }
}

fn handle_event(data: &[u8], mut delta: impl FnMut(&str)) -> Result<bool, String> {
    let event: Value = serde_json::from_slice(data).map_err(|_| "模型返回无法解析的流式事件")?;
    if !event["error"].is_null() {
        return Err("模型服务报告错误".into());
    }
    let choice = &event["choices"][0];
    if choice["delta"]["tool_calls"]
        .as_array()
        .is_some_and(|calls| !calls.is_empty())
        || choice["finish_reason"] == "tool_calls"
    {
        return Err("此 Rust 内核尚未接入模型工具调用".into());
    }
    if let Some(text) = choice["delta"]["content"].as_str() {
        delta(text);
    }
    Ok(choice["finish_reason"].is_string())
}

fn handle_response(
    data: &[u8],
    had_text: bool,
    mut delta: impl FnMut(&str),
) -> Result<bool, String> {
    let event: Value = serde_json::from_slice(data).map_err(|_| "模型返回无法解析的流式事件")?;
    let incomplete = || "Responses 返回不完整，已保留部分回答".to_owned();
    match event["type"].as_str().unwrap_or("") {
        "error" | "response.failed" | "response.incomplete" => return Err(incomplete()),
        "response.output_text.delta" | "response.refusal.delta" => {
            if let Some(text) = event["delta"].as_str() {
                delta(text);
            }
        }
        "response.completed" => {
            let response = &event["response"];
            let output = response["output"]
                .as_array()
                .filter(|items| !items.is_empty())
                .ok_or_else(incomplete)?;
            if response["status"] != "completed" || !response["error"].is_null() {
                return Err(incomplete());
            }
            let mut text = String::new();
            for item in output {
                if item["status"]
                    .as_str()
                    .is_some_and(|status| status != "completed")
                {
                    return Err(incomplete());
                }
                match item["type"].as_str() {
                    Some("function_call") => return Err("此 Rust 内核尚未接入模型工具调用".into()),
                    Some("reasoning") => {}
                    Some("message") => {
                        for content in item["content"].as_array().into_iter().flatten() {
                            let value = match content["type"].as_str() {
                                Some("output_text") => content["text"].as_str(),
                                Some("refusal") => content["refusal"].as_str(),
                                _ => None,
                            };
                            if let Some(value) = value {
                                text.push_str(value);
                            }
                        }
                    }
                    _ => return Err(incomplete()),
                }
            }
            if !had_text && !text.is_empty() {
                delta(&text);
            }
            return Ok(true);
        }
        _ => {}
    }
    Ok(false)
}
