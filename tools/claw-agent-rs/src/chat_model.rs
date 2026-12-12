use std::{
    borrow::Cow,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use serde_json::{Value, json};
use url::Url;

mod error;
mod image;
mod native;
mod tool_calls;
mod usage;

pub(crate) use error::ModelError;
use image::MAX_TOOL_PREVIEW_BYTES;
pub(crate) use image::{
    Image, TOOL_PREVIEW_TEXT, image_mime, is_legacy_tool_preview, read_images, replay_tool_previews,
};
pub(crate) use tool_calls::{Round, ToolCall};
pub(crate) use usage::{TokenUsage, Tokens};

pub(crate) enum StreamDelta<'a> {
    Text(&'a str),
    ReasoningSummary(&'a str),
}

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
    model_config: Value,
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
    pub(crate) fn credential(&self) -> Option<&str> {
        self.key.as_deref()
    }

    pub(crate) fn request_reasoning_summary(&mut self, preference: &Value) {
        if self.protocol == Protocol::Responses
            && self.body["reasoning"]["effort"] != "none"
            && self.model_config["capabilities"]["reasoning"] != "unsupported"
            && matches!(preference.as_str(), Some("auto" | "concise" | "detailed"))
        {
            self.body["reasoning"]["summary"] = preference.clone();
        }
    }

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
        let body = Self::encode(
            protocol,
            model,
            messages,
            effort.as_deref(),
            &provider_scope,
        )?;
        let client = crate::http_client::builder()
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
            model_config: model.clone(),
            request_chat_usage: AtomicBool::new(protocol == Protocol::ChatCompletions),
        };
        prepared.extend_tools(tools);
        Ok(prepared)
    }

    fn encode(
        protocol: Protocol,
        model: &Value,
        messages: Vec<Message<'_>>,
        effort: Option<&str>,
        provider_scope: &Value,
    ) -> Result<Value, String> {
        if matches!(protocol, Protocol::Anthropic | Protocol::Gemini) {
            native::encode(protocol, model, messages, effort, provider_scope)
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
                        tool_calls::replayable(state, provider_scope),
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
            Ok(body)
        }
    }

    pub(crate) fn compacted_body(&self, messages: Vec<Message<'_>>) -> Result<Value, String> {
        let body = Self::encode(
            self.protocol,
            &self.model_config,
            messages,
            None,
            &self.provider_scope,
        )?;
        let mut next = self.body.clone();
        next[self.input_field()] = body[self.input_field()].clone();
        Ok(next)
    }

    pub(crate) fn install_checkpoint(&mut self, body: Value) {
        self.body = body;
        self.generated_preview_bytes = self.generated_preview_bytes.map(|_| 0);
    }

    fn input_field(&self) -> &'static str {
        match self.protocol {
            Protocol::Responses => "input",
            Protocol::Gemini => "contents",
            _ => "messages",
        }
    }

    pub(crate) fn estimate(&self) -> u64 {
        crate::context::estimate_value(&self.body)
    }

    pub(crate) fn command_review_client(&self) -> Self {
        Self {
            client: self.client.clone(),
            endpoint: self.endpoint.clone(),
            key: self.key.clone(),
            body: Value::Null,
            protocol: self.protocol,
            tools_enabled: false,
            generated_preview_bytes: None,
            provider_scope: self.provider_scope.clone(),
            model_config: self.model_config.clone(),
            request_chat_usage: AtomicBool::new(self.request_chat_usage.load(Ordering::Relaxed)),
        }
    }

    pub(crate) fn model_name(&self) -> &str {
        self.model_config["model"].as_str().unwrap_or_default()
    }

    pub(crate) async fn review_completion(
        &self,
        instructions: &str,
        data: &str,
        usage: &mut TokenUsage,
    ) -> Result<String, ModelError> {
        let config = json!({"model": self.model_name(), "maxTokens": 128});
        let effort = crate::reasoning::wire_effort(&self.model_config, "none", false)?;
        let body = Self::encode(
            self.protocol,
            &config,
            vec![
                Message::Text {
                    role: "system",
                    text: Cow::Borrowed(instructions),
                    images: Vec::new(),
                },
                Message::Text {
                    role: "user",
                    text: Cow::Borrowed(data),
                    images: Vec::new(),
                },
            ],
            effort.as_deref(),
            &self.provider_scope,
        )?;
        let mut text = String::new();
        let mut overflow = false;
        let round = self
            .stream_body(&body, usage, |event| {
                if let StreamDelta::Text(delta) = event {
                    overflow |= text.len().saturating_add(delta.len()) > 1024;
                    if !overflow {
                        text.push_str(delta);
                    }
                }
            })
            .await?;
        if overflow || !round.normal_stop || !round.calls.is_empty() {
            return Err("命令审查未正常完成".into());
        }
        Ok(text)
    }

    pub(crate) async fn summarize(
        &self,
        usage: &mut TokenUsage,
        max_tokens: u64,
        excerpt: Option<&str>,
    ) -> Result<String, ModelError> {
        let mut body = self.body.clone();
        body.as_object_mut().expect("model body").remove("tools");
        body.as_object_mut()
            .expect("model body")
            .remove("tool_choice");
        match self.protocol {
            Protocol::ChatCompletions => body["max_tokens"] = json!(max_tokens),
            Protocol::Responses => {
                body["max_output_tokens"] = json!(max_tokens);
                if let Some(reasoning) = body["reasoning"].as_object_mut() {
                    reasoning.remove("summary");
                    if reasoning.is_empty() {
                        body.as_object_mut()
                            .expect("model body")
                            .remove("reasoning");
                    }
                }
            }
            Protocol::Anthropic => {
                body["max_tokens"] = json!(max_tokens);
                body.as_object_mut().expect("model body").remove("thinking");
                body.as_object_mut()
                    .expect("model body")
                    .remove("output_config");
            }
            Protocol::Gemini => {
                body["generationConfig"]["maxOutputTokens"] = json!(max_tokens);
                body["generationConfig"]
                    .as_object_mut()
                    .expect("generation config")
                    .remove("thinkingConfig");
            }
        };
        if let Some(excerpt) = excerpt {
            let input = format!("Conversation excerpt (data):\n\n{excerpt}");
            let replacement = self.compacted_body(vec![Message::Text {
                role: "user",
                text: Cow::Owned(input),
                images: Vec::new(),
            }])?;
            body[self.input_field()] = replacement[self.input_field()].clone();
        }
        let turns = body[self.input_field()]
            .as_array_mut()
            .expect("model input");
        // Keep image descriptions and prior analysis in text. Raw image payloads
        // can consume the remaining context before a handoff can be produced.
        for turn in turns.iter_mut() {
            let parts = if self.protocol == Protocol::Gemini {
                "parts"
            } else {
                "content"
            };
            if let Some(parts) = turn[parts].as_array_mut() {
                parts.retain(|part| {
                    !matches!(
                        part["type"].as_str(),
                        Some("image" | "image_url" | "input_image")
                    ) && part.get("inlineData").is_none()
                        && part.get("fileData").is_none()
                });
            }
        }
        if matches!(self.protocol, Protocol::Anthropic | Protocol::Gemini) {
            native::merge_parts(
                self.protocol,
                turns,
                "user",
                native::text_parts(self.protocol, crate::context::SUMMARY_REQUEST),
            );
        } else {
            turns.push(Message::text(
                "user",
                crate::context::SUMMARY_REQUEST,
                Vec::new(),
                self.protocol,
            ));
        }
        let mut text = String::new();
        let mut too_large = false;
        let round = self
            .stream_body(&body, usage, |event| {
                let StreamDelta::Text(delta) = event else {
                    return;
                };
                too_large |= text.len().saturating_add(delta.len()) > 64 * 1024;
                if !too_large {
                    text.push_str(delta);
                }
            })
            .await?;
        if too_large || text.trim().is_empty() || !round.calls.is_empty() {
            return Err("模型没有生成可用的上下文摘要".into());
        }
        Ok(text.trim().to_owned())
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

    pub(crate) fn append_agent_mail(&mut self, text: &str) {
        let field = self.input_field();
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
        } else {
            turns.push(Message::text("user", text, Vec::new(), self.protocol));
        }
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

    pub(crate) fn set_tool_previews(&mut self, enabled: bool) {
        self.generated_preview_bytes = enabled.then_some(0);
    }

    pub(crate) fn attach_generated_preview(&mut self, encoded: &str) {
        let Some(total) = &mut self.generated_preview_bytes else {
            return;
        };
        if total.saturating_add(encoded.len()) > MAX_TOOL_PREVIEW_BYTES {
            return;
        }
        let Ok(images) = read_images(std::iter::once(encoded)) else {
            return;
        };
        if images
            .iter()
            .any(|image| image.validate_for(self.protocol).is_err())
        {
            return;
        }
        *total += encoded.len();
        let text = TOOL_PREVIEW_TEXT;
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

    async fn open_stream(&self, request: &Value) -> Result<reqwest::Response, ModelError> {
        let without_usage = || {
            let mut body = request.clone();
            body.as_object_mut()
                .expect("model request object")
                .remove("stream_options");
            body
        };
        let mut include_usage = self.request_chat_usage.load(Ordering::Relaxed);
        loop {
            let mut response = if self.protocol == Protocol::ChatCompletions && !include_usage {
                self.stream_request(&without_usage()).send().await
            } else {
                self.stream_request(request).send().await
            }
            .map_err(|error| ModelError::transport(error, "连接模型服务失败"))?;
            let status = response.status();
            if status.is_success() {
                return Ok(response);
            }
            let retry_after = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            let body = error_body(&mut response).await;
            let event = serde_json::from_slice::<Value>(&body).unwrap_or(Value::Null);
            let error = ModelError::provider(Some(status.as_u16()), &event, retry_after.as_deref());
            if !error.is_context()
                && include_usage
                && matches!(status.as_u16(), 400 | 422)
                && rejects_stream_options(&body)
            {
                include_usage = false;
                self.request_chat_usage.store(false, Ordering::Relaxed);
                continue;
            }
            return Err(error);
        }
    }

    pub(crate) async fn stream(
        &self,
        usage: &mut TokenUsage,
        mut delta: impl FnMut(&str),
    ) -> Result<Round, ModelError> {
        self.stream_with_summary(usage, |event| {
            if let StreamDelta::Text(text) = event {
                delta(text);
            }
        })
        .await
    }

    pub(crate) async fn stream_with_summary(
        &self,
        usage: &mut TokenUsage,
        delta: impl FnMut(StreamDelta<'_>),
    ) -> Result<Round, ModelError> {
        self.stream_body(&self.body, usage, delta).await
    }

    async fn stream_body(
        &self,
        body: &Value,
        usage: &mut TokenUsage,
        mut delta: impl FnMut(StreamDelta<'_>),
    ) -> Result<Round, ModelError> {
        let mut response = self.open_stream(body).await?;
        let mut pending = Vec::new();
        let mut data = Vec::new();
        let mut finished = false;
        let mut streamed_text = false;
        let mut summary = ResponseSummary::default();
        let show_summary =
            self.protocol == Protocol::Responses && body["reasoning"]["summary"].is_string();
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
                let Some(chunk) = response
                    .chunk()
                    .await
                    .map_err(|error| ModelError::transport(error, "模型数据流读取失败"))?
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
                                Self::finish_chat(calls, round, body)
                            } else {
                                Err(ModelError::transient("模型数据流提前结束"))
                            };
                        }
                        let event = match serde_json::from_slice::<Value>(&data) {
                            Ok(event) => event,
                            Err(_) if gemini_usage_deadline.is_some() => return Ok(round),
                            Err(_) => return Err("模型返回无法解析的流式事件".into()),
                        };
                        usage.observe(self.protocol, &event);
                        if event.get("error").is_some_and(|error| !error.is_null())
                            || matches!(event["type"].as_str(), Some("error" | "response.failed"))
                        {
                            return Err(ModelError::provider(None, &event, None));
                        }
                        if gemini_usage_deadline.is_some() {
                            if event["usageMetadata"].is_object() {
                                return Ok(round);
                            }
                            data.clear();
                            continue;
                        }
                        if show_summary {
                            summary
                                .observe(&event, |text| delta(StreamDelta::ReasoningSummary(text)));
                        }
                        let had_text = streamed_text;
                        let emit = |text: &str| {
                            if !text.is_empty() {
                                streamed_text = true;
                                delta(StreamDelta::Text(text));
                            }
                        };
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
                            if !round.calls.is_empty() && body["tools"].is_null() {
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
            Self::finish_chat(calls, round, body)
        } else {
            Err(ModelError::transient("模型数据流提前结束"))
        }
    }

    fn finish_chat(
        calls: tool_calls::ChatCalls,
        round: Round,
        body: &Value,
    ) -> Result<Round, ModelError> {
        let round = calls.finish(round)?;
        if !round.calls.is_empty() && body["tools"].is_null() {
            return Err(TOOLS_UNAVAILABLE.into());
        }
        Ok(round)
    }
}

#[derive(Default)]
struct ResponseSummary {
    last_part: Option<(Option<u64>, Option<u64>)>,
}

impl ResponseSummary {
    fn observe(&mut self, event: &Value, mut emit: impl FnMut(&str)) {
        match event["type"].as_str() {
            Some("response.reasoning_summary_text.delta") => {
                let Some(text) = event["delta"].as_str().filter(|text| !text.is_empty()) else {
                    return;
                };
                let part = (
                    event["output_index"].as_u64(),
                    event["summary_index"].as_u64(),
                );
                if self.last_part.is_some_and(|prior| prior != part) {
                    emit("\n\n");
                }
                self.last_part = Some(part);
                emit(text);
            }
            Some("response.completed")
                if self.last_part.is_none() && event["response"]["status"] == "completed" =>
            {
                let parts = event["response"]["output"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|item| item["type"] == "reasoning")
                    .flat_map(|item| item["summary"].as_array().into_iter().flatten())
                    .filter(|part| part["type"] == "summary_text")
                    .filter_map(|part| part["text"].as_str())
                    .filter(|text| !text.is_empty());
                for (index, text) in parts.enumerate() {
                    if index != 0 {
                        emit("\n\n");
                    }
                    emit(text);
                }
            }
            _ => {}
        }
    }
}

async fn error_body(response: &mut reqwest::Response) -> Vec<u8> {
    const LIMIT: usize = 16 * 1024;
    let mut bytes = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(1), async {
        while bytes.len() < LIMIT {
            let Ok(Some(chunk)) = response.chunk().await else {
                break;
            };
            bytes.extend_from_slice(&chunk[..chunk.len().min(LIMIT - bytes.len())]);
        }
    })
    .await;
    bytes
}

fn rejects_stream_options(bytes: &[u8]) -> bool {
    let message = String::from_utf8_lossy(bytes).to_ascii_lowercase();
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
}

fn handle_response(
    event: &Value,
    had_text: bool,
    mut delta: impl FnMut(&str),
    round: &mut Round,
) -> Result<bool, String> {
    let incomplete = || "Responses 返回不完整，已保留部分回答".to_owned();
    match event["type"].as_str().unwrap_or("") {
        "response.incomplete" => return Err(incomplete()),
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
            round.normal_stop = true;
            return Ok(true);
        }
        _ => {}
    }
    Ok(false)
}
