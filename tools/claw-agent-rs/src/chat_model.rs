use std::{
    borrow::Cow,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use serde_json::{Value, json};
use url::Url;

mod image;
mod native;
mod tool_calls;
mod usage;

pub(crate) use image::{Image, image_mime, read_images};
pub(crate) use tool_calls::{Round, ToolCall};
pub(crate) use usage::{TokenUsage, Tokens};

pub(crate) enum Message<'a> {
    Text {
        role: &'a str,
        text: Cow<'a, str>,
        images: Vec<Image<'a>>,
    },
    Calls {
        text: &'a str,
        calls: Vec<ToolCall>,
        state: &'a Value,
    },
    Result {
        call_id: &'a str,
        text: &'a str,
        failed: bool,
    },
}

impl Message<'_> {
    fn text(role: &str, text: &str, images: Vec<Image<'_>>, protocol: Protocol) -> Value {
        if images.is_empty() {
            return json!({"role":role,"content":text});
        }
        let mut content = vec![json!({"type":if protocol == Protocol::Responses {
            "input_text"
        } else {
            "text"
        },"text":text})];
        content.extend(images.into_iter().map(|image| image.wire(protocol)));
        json!({"role":role,"content":content})
    }
}

const TOOLS_UNAVAILABLE: &str = "当前模型请求未启用这些工具";
const MAX_EVENT_BYTES: usize = 4 * 1024 * 1024;

pub(crate) struct ChatModel {
    client: reqwest::Client,
    endpoint: Url,
    key: Option<String>,
    body: Value,
    protocol: Protocol,
    tools_enabled: bool,
    generated_preview_bytes: Option<usize>,
    provider_scope: Value,
    request_chat_usage: AtomicBool,
}

#[derive(Clone, Copy, PartialEq)]
enum Protocol {
    ChatCompletions,
    Responses,
    Anthropic,
    Gemini,
}

impl ChatModel {
    pub(crate) fn prepare(
        model: &Value,
        messages: Vec<Message<'_>>,
        key: Option<String>,
        allow_keyless: bool,
        tools: Vec<Value>,
    ) -> Result<Self, String> {
        let protocol = match model["apiProtocol"].as_str().unwrap_or("") {
            "" | "chat-completions" => Protocol::ChatCompletions,
            "responses" => Protocol::Responses,
            "anthropic-messages" => Protocol::Anthropic,
            "gemini" => Protocol::Gemini,
            protocol => return Err(format!("此 Rust 内核尚未接入模型协议 {protocol}")),
        };
        let native = matches!(protocol, Protocol::Anthropic | Protocol::Gemini);
        for message in &messages {
            if let Message::Text { images, .. } = message {
                if !images.is_empty() && model["capabilities"]["vision"] == "unsupported" {
                    return Err("当前模型不支持图片输入，请切换到支持图片的模型".into());
                }
                for image in images {
                    image.validate_for(protocol)?;
                }
            }
        }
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
        if protocol == Protocol::Gemini {
            let configured_name = model["model"].as_str().unwrap_or("");
            let model_name = configured_name
                .strip_prefix("models/")
                .unwrap_or(configured_name);
            if model_name.is_empty() || model_name.contains(['/', '?', '#', '\\']) {
                return Err("无效的 Gemini 模型 ID".into());
            }
            endpoint
                .path_segments_mut()
                .map_err(|_| "无效的 Gemini 端点")?
                .pop_if_empty()
                .push("models")
                .push(&format!("{model_name}:streamGenerateContent"));
            endpoint.query_pairs_mut().append_pair("alt", "sse");
        } else {
            let path = endpoint.path().trim_end_matches('/');
            let suffix = match protocol {
                Protocol::ChatCompletions => ["chat", "completions"].as_slice(),
                Protocol::Responses => ["responses"].as_slice(),
                Protocol::Anthropic => ["messages"].as_slice(),
                Protocol::Gemini => unreachable!(),
            };
            if !path.ends_with(&format!("/{}", suffix.join("/"))) {
                endpoint
                    .path_segments_mut()
                    .map_err(|_| "无效的模型端点")?
                    .pop_if_empty()
                    .extend(suffix);
            }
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
        let effort = model["reasoningEffort"].as_str().unwrap_or("");
        let explicit = model["reasoningExplicit"].as_bool().unwrap_or(false);
        let effort = crate::reasoning::wire_effort(model, effort, explicit)?;
        let protocol_name = match protocol {
            Protocol::Responses => "responses",
            Protocol::Anthropic => "anthropic-messages",
            Protocol::Gemini => "gemini",
            Protocol::ChatCompletions => "chat-completions",
        };
        let provider_scope = json!({"providerId":model["providerId"].as_i64().unwrap_or_default(),"protocol":protocol_name,"baseUrl":base,"model":model["model"]});
        let body = if native {
            native::encode(
                protocol,
                model,
                messages,
                effort.as_deref(),
                &provider_scope,
            )?
        } else {
            let mut input = Vec::new();
            for message in messages {
                match message {
                    Message::Text { role, text, images } => {
                        input.push(Message::text(role, &text, images, protocol))
                    }
                    Message::Calls { text, calls, state } => tool_calls::append_calls(
                        &mut input,
                        protocol,
                        text,
                        &calls,
                        tool_calls::replayable(state, &provider_scope),
                    ),
                    Message::Result { call_id, text, .. } => {
                        input.push(tool_calls::output(protocol, call_id, text))
                    }
                }
            }
            let mut body = if protocol == Protocol::Responses {
                json!({"model":model["model"],"input":input,"stream":true,"store":false})
            } else {
                json!({"model":model["model"],"messages":input,"stream":true,
                    "stream_options":{"include_usage":true}})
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
            if let Some(effort) = effort {
                if protocol == Protocol::Responses {
                    body["reasoning"] = json!({"effort":effort});
                } else {
                    body["reasoning_effort"] = json!(effort);
                }
            }
            body
        };
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(600))
            .build()
            .map_err(|_| "无法初始化模型 HTTP 客户端")?;
        let mut prepared = Self {
            client,
            endpoint,
            key,
            body,
            protocol,
            tools_enabled: model["capabilities"]["tools"] != "unsupported",
            generated_preview_bytes: (model["capabilities"]["vision"] == "supported").then_some(0),
            provider_scope,
            request_chat_usage: AtomicBool::new(protocol == Protocol::ChatCompletions),
        };
        prepared.extend_tools(tools);
        Ok(prepared)
    }

    pub(crate) fn state(&self, round: &Round) -> Option<Value> {
        if round.calls.is_empty() || round.output.is_empty() {
            return None;
        }
        let mut result = self.provider_scope.clone();
        result["output"] = json!(round.output);
        Some(result)
    }

    pub(crate) fn follow_tools(&mut self, text: &str, round: &Round, results: &[String]) {
        if matches!(self.protocol, Protocol::Anthropic | Protocol::Gemini) {
            native::append_round(self.protocol, &mut self.body, round, results);
            return;
        }
        let field = if self.protocol == Protocol::Responses {
            "input"
        } else {
            "messages"
        };
        let messages = self.body[field]
            .as_array_mut()
            .expect("tool-capable protocol input");
        tool_calls::append_calls(
            messages,
            self.protocol,
            text,
            &round.calls,
            Some(&round.output),
        );
        messages.extend(
            round
                .calls
                .iter()
                .zip(results)
                .map(|(call, result)| tool_calls::output(self.protocol, &call.id, result)),
        );
    }

    pub(crate) fn follow_goal(&mut self, answer: &str, round: &Round, goal: &str) {
        if matches!(self.protocol, Protocol::Anthropic | Protocol::Gemini) {
            native::append_round(self.protocol, &mut self.body, round, &[]);
            self.append_current_context(goal);
            return;
        }
        let field = if self.protocol == Protocol::Responses {
            "input"
        } else {
            "messages"
        };
        let turns = self.body[field].as_array_mut().expect("model input");
        if !answer.is_empty() {
            turns.push(Message::text(
                "assistant",
                answer,
                Vec::new(),
                self.protocol,
            ));
        }
        turns.push(Message::text("user", goal, Vec::new(), self.protocol));
    }

    pub(crate) fn append_current_context(&mut self, text: &str) {
        let field = match self.protocol {
            Protocol::Gemini => "contents",
            Protocol::Responses => "input",
            _ => "messages",
        };
        let Some(turns) = self.body[field].as_array_mut() else {
            return;
        };
        if matches!(self.protocol, Protocol::Anthropic | Protocol::Gemini) {
            native::merge_parts(
                self.protocol,
                turns,
                "user",
                native::text_parts(self.protocol, text),
            );
        } else if let Some(last) = turns.last_mut().filter(|item| item["role"] == "user") {
            if let Some(prior) = last["content"].as_str() {
                last["content"] = json!(format!("{prior}\n\n{text}"));
            } else if let Some(parts) = last["content"].as_array_mut() {
                let kind = if self.protocol == Protocol::Responses {
                    "input_text"
                } else {
                    "text"
                };
                parts.push(json!({"type":kind,"text":text}));
            }
        }
    }

    pub(crate) fn attach_generated_preview(&mut self, encoded: &str) {
        let Some(total) = &mut self.generated_preview_bytes else {
            return;
        };
        if total.saturating_add(encoded.len()) > 8 * 1024 * 1024 {
            return;
        }
        let Ok(images) = read_images(std::iter::once(encoded)) else {
            return;
        };
        *total += encoded.len();
        let text = "Preview of the image just generated by the tool.";
        match self.protocol {
            Protocol::Anthropic | Protocol::Gemini => {
                let field = if self.protocol == Protocol::Gemini {
                    "contents"
                } else {
                    "messages"
                };
                let turns = self.body[field].as_array_mut().expect("native model input");
                let mut parts = native::text_parts(self.protocol, text);
                parts.extend(images.into_iter().map(|image| image.wire(self.protocol)));
                native::merge_parts(self.protocol, turns, "user", parts);
            }
            protocol => {
                let field = if protocol == Protocol::Responses {
                    "input"
                } else {
                    "messages"
                };
                self.body[field]
                    .as_array_mut()
                    .expect("model input")
                    .push(Message::text("user", text, images, protocol));
            }
        }
    }

    pub(crate) fn tools_enabled(&self) -> bool {
        self.tools_enabled
    }

    pub(crate) fn replace_tools(&mut self, definitions: Vec<Value>) {
        if let Some(body) = self.body.as_object_mut() {
            body.remove("tools");
        }
        self.extend_tools(definitions);
    }

    fn extend_tools(&mut self, definitions: Vec<Value>) {
        if !self.tools_enabled || definitions.is_empty() {
            return;
        }
        if self.body.get("tools").is_none() {
            self.body["tools"] = if self.protocol == Protocol::Gemini {
                json!([{"functionDeclarations": []}])
            } else {
                json!([])
            };
            if self.protocol == Protocol::Responses {
                self.body["include"] = json!(["reasoning.encrypted_content"]);
            }
        }
        let tools = if self.protocol == Protocol::Gemini {
            &mut self.body["tools"][0]["functionDeclarations"]
        } else {
            &mut self.body["tools"]
        };
        tools.as_array_mut().expect("constructed tools array").extend(
            definitions.into_iter().map(|tool| match self.protocol {
                Protocol::Anthropic => json!({"name":tool["name"],"description":tool["description"],"input_schema":tool["parameters"]}),
                Protocol::Gemini => json!({"name":tool["name"],"description":tool["description"],"parametersJsonSchema":tool["parameters"]}),
                protocol => tool_calls::definition(protocol, tool),
            }),
        );
    }

    fn stream_request(&self, body: &Value) -> reqwest::RequestBuilder {
        let mut request = self
            .client
            .post(self.endpoint.clone())
            .header("Accept", "text/event-stream")
            .json(body);
        if self.protocol == Protocol::Anthropic {
            request = request.header("anthropic-version", "2023-06-01");
        }
        if let Some(key) = &self.key {
            request = match self.protocol {
                Protocol::Anthropic => request.header("x-api-key", key),
                Protocol::Gemini => request.header("x-goog-api-key", key),
                _ => request.bearer_auth(key),
            };
        }
        request
    }

    async fn open_stream(&self) -> Result<reqwest::Response, String> {
        let without_usage = || {
            let mut body = self.body.clone();
            body.as_object_mut()
                .expect("model request object")
                .remove("stream_options");
            body
        };
        let include_usage = self.request_chat_usage.load(Ordering::Relaxed);
        let mut response = if self.protocol == Protocol::ChatCompletions && !include_usage {
            self.stream_request(&without_usage()).send().await
        } else {
            self.stream_request(&self.body).send().await
        }
        .map_err(|_| "连接模型服务失败")?;
        if include_usage
            && matches!(response.status().as_u16(), 400 | 422)
            && rejects_stream_options(&mut response).await
        {
            // The first request was rejected before receiving a completion.
            self.request_chat_usage.store(false, Ordering::Relaxed);
            response = self
                .stream_request(&without_usage())
                .send()
                .await
                .map_err(|_| "连接模型服务失败")?;
        }
        if !response.status().is_success() {
            return Err(format!("模型服务返回 HTTP {}", response.status().as_u16()));
        }
        Ok(response)
    }

    pub(crate) async fn stream(
        &self,
        usage: &mut TokenUsage,
        mut delta: impl FnMut(&str),
    ) -> Result<Round, String> {
        let mut response = self.open_stream().await?;
        let mut pending = Vec::new();
        let mut data = Vec::new();
        let mut finished = false;
        let mut streamed_text = false;
        let mut native_stream = native::AnthropicStream::default();
        let mut gemini_stream = native::GeminiStream::default();
        let mut calls = tool_calls::ChatCalls::default();
        let mut round = Round::default();
        let mut gemini_usage_deadline = None;
        loop {
            let chunk = if let Some(deadline) = gemini_usage_deadline {
                match tokio::time::timeout_at(deadline, response.chunk()).await {
                    Ok(Ok(Some(chunk))) => chunk,
                    _ => return Ok(round),
                }
            } else {
                let Some(chunk) = response.chunk().await.map_err(|_| "模型数据流读取失败")?
                else {
                    break;
                };
                chunk
            };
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
                            if gemini_usage_deadline.is_some() {
                                return Ok(round);
                            }
                            return if self.protocol == Protocol::ChatCompletions || finished {
                                self.finish_chat(calls, round)
                            } else {
                                Err("模型数据流提前结束".into())
                            };
                        }
                        let had_text = streamed_text;
                        let emit = |text: &str| {
                            if !text.is_empty() {
                                streamed_text = true;
                                delta(text);
                            }
                        };
                        let event = match serde_json::from_slice::<Value>(&data) {
                            Ok(event) => event,
                            Err(_) if gemini_usage_deadline.is_some() => return Ok(round),
                            Err(_) => return Err("模型返回无法解析的流式事件".into()),
                        };
                        usage.observe(self.protocol, &event);
                        if gemini_usage_deadline.is_some() {
                            if event["usageMetadata"].is_object() {
                                return Ok(round);
                            }
                            data.clear();
                            continue;
                        }
                        let complete = match self.protocol {
                            Protocol::ChatCompletions => {
                                finished |= calls.apply(&event, emit)?;
                                false
                            }
                            Protocol::Responses => {
                                handle_response(&event, had_text, emit, &mut round)?
                            }
                            Protocol::Anthropic => native_stream.apply(&event, emit, &mut round)?,
                            Protocol::Gemini => gemini_stream.apply(&event, emit, &mut round)?,
                        };
                        if complete {
                            if !round.calls.is_empty() && self.body["tools"].is_null() {
                                return Err(TOOLS_UNAVAILABLE.into());
                            }
                            if self.protocol != Protocol::Gemini
                                || event["usageMetadata"].is_object()
                            {
                                return Ok(round);
                            }
                            // Some gateways send usage in a separate event after STOP.
                            gemini_usage_deadline =
                                Some(tokio::time::Instant::now() + Duration::from_millis(250));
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
                    if gemini_usage_deadline.is_some() {
                        return Ok(round);
                    }
                    return Err("模型事件超过大小限制".into());
                }
            }
            pending.drain(..consumed);
            if pending.len() > MAX_EVENT_BYTES {
                if gemini_usage_deadline.is_some() {
                    return Ok(round);
                }
                return Err("模型事件超过大小限制".into());
            }
        }
        if finished {
            self.finish_chat(calls, round)
        } else {
            Err("模型数据流提前结束".into())
        }
    }

    fn finish_chat(&self, calls: tool_calls::ChatCalls, round: Round) -> Result<Round, String> {
        let round = calls.finish(round)?;
        if !round.calls.is_empty() && self.body["tools"].is_null() {
            return Err(TOOLS_UNAVAILABLE.into());
        }
        Ok(round)
    }
}

async fn rejects_stream_options(response: &mut reqwest::Response) -> bool {
    tokio::time::timeout(Duration::from_secs(1), async {
        let mut bytes = Vec::new();
        while bytes.len() < 8192 {
            let Ok(Some(chunk)) = response.chunk().await else {
                break;
            };
            let remaining = 8192 - bytes.len();
            bytes.extend_from_slice(&chunk[..remaining.min(chunk.len())]);
        }
        let message = String::from_utf8_lossy(&bytes).to_ascii_lowercase();
        (message.contains("stream_options") || message.contains("include_usage"))
            && [
                "unsupported",
                "not supported",
                "unexpected",
                "unrecognized",
                "unknown",
                "not permitted",
                "extra_forbidden",
            ]
            .iter()
            .any(|marker| message.contains(marker))
    })
    .await
    .unwrap_or(false)
}

fn handle_response(
    event: &Value,
    had_text: bool,
    mut delta: impl FnMut(&str),
    round: &mut Round,
) -> Result<bool, String> {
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
                    Some("function_call") => round.calls.push(ToolCall::response(item)?),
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
            tool_calls::validate(&round.calls)?;
            round.output = output.clone();
            return Ok(true);
        }
        _ => {}
    }
    Ok(false)
}
