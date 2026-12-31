use std::{
    borrow::Cow,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use serde_json::{Value, json};
use url::Url;

#[cfg(feature = "copilot")]
pub(crate) mod copilot;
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
    google_cloud_auth: bool,
    chatgpt_account: Option<AccountReference>,
    estimated: std::sync::OnceLock<u64>,
    body: Value,
    protocol: Protocol,
    tools_enabled: bool,
    generated_preview_bytes: Option<usize>,
    provider_scope: Value,
    model_config: Value,
    request_chat_usage: AtomicBool,
}

#[derive(Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct AccountReference {
    database: std::path::PathBuf,
    provider_id: i64,
}

#[derive(Clone, Copy, PartialEq)]
enum Protocol {
    ChatCompletions,
    Responses,
    Anthropic,
    Gemini,
}

// Keep the full structured meter on turn/runtime, and send only known values to the model.
fn runtime_note(state: &Value) -> String {
    let mut note = format!("[AIClaw context≈{}", state["estimatedTokens"]);
    if let Some(window) = state["window"].as_u64().filter(|&n| n > 0) {
        note.push_str(&format!("/{window}"));
    }
    if let Some(used) = state["usage"]["totalTokens"].as_u64().filter(|&n| n > 0) {
        note.push_str(&format!(" used={used} tokens"));
    }
    if let Some(ms) = state["elapsedMs"].as_u64() {
        note.push_str(&format!(" elapsed={ms}ms"));
    }
    let remaining = &state["remainingBudget"];
    if let Some(tokens) = remaining["tokens"].as_u64() {
        note.push_str(&format!(" remaining={tokens} tokens"));
    }
    if let Some(ms) = remaining["timeMs"].as_u64() {
        note.push_str(&format!(" timeLeft={ms}ms"));
    }
    if let Some(usd) = remaining["estimatedUsd"].as_f64() {
        note.push_str(&format!(" estimatedUsdLeft={usd:.6}"));
    }
    if state["toolRoundsLeft"] == 0 {
        note.push_str(" No tool rounds left. Reply without tools. Summarize verified progress and any unfinished work.");
    } else if state["toolRoundsLeft"] == 1 {
        note.push_str(" One tool round left. Prioritize essential checks and prepare your answer.");
    } else if state["checkpointSuggested"] == true {
        note.push_str(" High context: use context_archive checkpoint for progress, constraints and next steps; archive finished reads, keep critical evidence. Recover via list + read_tool_output.");
    }
    note.push(']');
    note
}

impl ChatModel {
    pub(crate) fn credential(&self) -> Option<&str> {
        self.key.as_deref()
    }

    pub(crate) fn apply_run_options(
        &mut self,
        run: &crate::runtime::RunOptions,
        summary: &Value,
    ) -> Result<(), String> {
        self.estimated.take();
        if let Some(level) = &run.verbosity {
            match self.protocol {
                Protocol::Responses => self.body["text"]["verbosity"] = json!(level),
                Protocol::ChatCompletions => self.body["verbosity"] = json!(level),
                _ => return Err("--verbosity requires Responses or Chat Completions".into()),
            }
        }
        if let Some(tier) = &run.service_tier {
            if !matches!(
                self.protocol,
                Protocol::Responses | Protocol::ChatCompletions
            ) {
                return Err("--service-tier requires Responses or Chat Completions".into());
            }
            self.body["service_tier"] = json!(tier);
        }
        if let Some(mode) = &run.summary {
            if mode != "none" {
                self.request_reasoning_summary(&json!(mode));
                if !self.body["reasoning"]["summary"].is_string() {
                    return Err(
                        "--reasoning-summary requires Responses with reasoning enabled".into(),
                    );
                }
            }
        } else {
            self.request_reasoning_summary(summary);
        }
        Ok(())
    }

    pub(crate) fn request_reasoning_summary(&mut self, preference: &Value) {
        if self.protocol == Protocol::Responses
            && self.body["reasoning"]["effort"] != "none"
            && self.model_config["capabilities"]["reasoning"] != "unsupported"
            && matches!(preference.as_str(), Some("auto" | "concise" | "detailed"))
        {
            self.body["reasoning"]["summary"] = preference.clone();
            self.estimated.take();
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
        let profile = model["serviceProfile"].as_str().unwrap_or_default();
        let google_cloud_auth = crate::providers::vertex::uses_adc(profile);
        let copilot = profile == "github-copilot";
        if copilot && (base != "https://api.githubcopilot.com" || protocol != Protocol::ChatCompletions) {
            return Err("GitHub Copilot 渠道使用官方 SDK".into());
        }
        if google_cloud_auth {
            crate::providers::vertex::validate_base(profile, &endpoint)?;
            if !matches!(
                (profile, protocol),
                ("vertex", Protocol::ChatCompletions) | ("vertex-claude", Protocol::Anthropic)
            ) {
                return Err("Google Vertex AI 渠道协议与端点不匹配".into());
            }
        }
        if profile == "vertex-claude" {
            let model_id = model["model"].as_str().unwrap_or_default();
            if model_id.is_empty()
                || !model_id.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b'@')
                })
            {
                return Err("无效的 Vertex AI Claude 模型 ID".into());
            }
            endpoint
                .path_segments_mut()
                .map_err(|_| "无效的 Google Vertex AI 端点")?
                .extend([
                    "publishers",
                    "anthropic",
                    "models",
                    &format!("{model_id}:streamRawPredict"),
                ]);
        } else if protocol == Protocol::Gemini {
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
        let chatgpt_account = if profile == "chatgpt-plan" {
            if endpoint.as_str() != "https://api.openai.com/v1/responses" || protocol != Protocol::Responses {
                return Err("ChatGPT 订阅渠道只连接 OpenAI Responses".into());
            }
            let account: AccountReference = serde_json::from_str(key.as_deref().ok_or("请连接 ChatGPT 账号")?)
                .map_err(|_| "请重新连接 ChatGPT 账号")?;
            Some(account)
        } else {
            None
        };
        let key = if chatgpt_account.is_some() { None } else { key };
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
        if key.is_none() && !allow_keyless && !private_endpoint && !google_cloud_auth && chatgpt_account.is_none() && !copilot {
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
            google_cloud_auth,
            chatgpt_account,
            estimated: Default::default(),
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
        self.estimated.take();
        self.body = body;
        self.generated_preview_bytes = self.generated_preview_bytes.map(|_| 0);
    }

    pub(crate) fn install_measured_checkpoint(&mut self, body: Value, estimate: u64) {
        self.install_checkpoint(body);
        self.estimated = std::sync::OnceLock::from(estimate);
    }

    fn input_field(&self) -> &'static str {
        match self.protocol {
            Protocol::Responses => "input",
            Protocol::Gemini => "contents",
            _ => "messages",
        }
    }

    pub(crate) fn latest_input_estimate(&self) -> u64 {
        self.body[self.input_field()]
            .as_array()
            .and_then(|items| items.last())
            .map(crate::context::estimate_value)
            .unwrap_or_default()
    }

    pub(crate) fn estimate(&self) -> u64 {
        *self.estimated.get_or_init(|| crate::context::estimate_value(&self.body))
    }

    pub(crate) fn summary_input(&self) -> &Value {
        &self.body[self.input_field()]
    }

    pub(crate) fn command_review_client(&self) -> Self {
        Self {
            client: self.client.clone(),
            endpoint: self.endpoint.clone(),
            key: self.key.clone(),
            google_cloud_auth: self.google_cloud_auth,
            chatgpt_account: self.chatgpt_account.clone(),
            estimated: Default::default(),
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

    // A separate, tool-free request using the session transport, including
    // subscription refresh. Do not copy chat history or allow nested tools.
    pub(crate) async fn desktop_completion(
        &self, instructions: &str, prompt: &str, jpeg: &str, usage: &mut TokenUsage,
    ) -> Result<String, ModelError> {
        let body = Self::encode(self.protocol, &json!({"model":self.model_name()}), vec![
            Message::Text {role:"system", text:instructions.into(), images:vec![]},
            Message::Text {role:"user", text:prompt.into(), images:read_images(std::iter::once(jpeg))?},
        ], None, &self.provider_scope)?;
        let mut output = String::new();
        let round = self.stream_body(&body,usage,|event| {
            if let StreamDelta::Text(text) = event && output.len() <= 4096 {
                output.push_str(text);
            }
        }).await?;
        if !round.normal_stop || !round.calls.is_empty() || output.trim().is_empty() || output.len()>4096 {
            return Err("桌面模型未返回有效的单步指令".into());
        }
        Ok(output.trim().to_owned())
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
        self.estimated.take();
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
        self.estimated.take();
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
        self.estimated.take();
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
        self.estimated.take();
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
        self.estimated.take();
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
        self.estimated.take();
        if let Some(body) = self.body.as_object_mut() {
            body.remove("tools");
        }
        self.extend_tools(definitions);
    }

    // Only upgrade an already visible control. A focused MCP request may exclude it.
    pub(crate) fn enable_checkpoints(&mut self) -> bool {
        let tools = if self.protocol == Protocol::Gemini {
            self.body.pointer_mut("/tools/0/functionDeclarations")
        } else {
            self.body.get_mut("tools")
        };
        let Some(items) = tools.and_then(Value::as_array_mut) else { return false };
        for item in items {
            let tool = if item["type"] == "function" && item["function"].is_object() {
                &mut item["function"]
            } else { item };
            if tool["name"] != "context_archive" { continue; }
            let key = match self.protocol {
                Protocol::Anthropic => "input_schema",
                Protocol::Gemini => "parametersJsonSchema",
                _ => "parameters",
            };
            if !tool[key]["properties"]["progress"].is_null() { return false; }
            let mut full = crate::context::checkpoint_definition();
            tool["description"] = full["description"].take();
            tool[key] = full["parameters"].take();
            self.estimated.take();
            return true;
        }
        false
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

    fn stream_request(&self, body: &Value, google_token: Option<&str>) -> reqwest::RequestBuilder {
        let body = if self.google_cloud_auth && self.protocol == Protocol::Anthropic {
            let mut native = body.clone();
            let fields = native.as_object_mut().expect("Anthropic request object");
            fields.remove("model");
            fields.insert("anthropic_version".into(), json!("vertex-2023-10-16"));
            Cow::Owned(native)
        } else {
            Cow::Borrowed(body)
        };
        let mut request = self
            .client
            .post(self.endpoint.clone())
            .header("Accept", "text/event-stream")
            .json(body.as_ref());
        if self.protocol == Protocol::Anthropic && !self.google_cloud_auth {
            request = request.header("anthropic-version", "2023-06-01");
        }
        if let Some(token) = google_token {
            request = request.bearer_auth(token);
        } else if let Some(key) = &self.key {
            request = match self.protocol {
                Protocol::Anthropic => request.header("x-api-key", key),
                Protocol::Gemini => request.header("x-goog-api-key", key),
                _ => request.bearer_auth(key),
            };
        }
        request
    }

    async fn open_stream(&self, request: &Value) -> Result<reqwest::Response, ModelError> {
        let mut token = if let Some(account) = &self.chatgpt_account {
            Some(crate::providers::chatgpt::access_for(&account.database, account.provider_id, None)
                .await.map_err(ModelError::from)?)
        } else if self.google_cloud_auth {
            Some(
                crate::providers::vertex::access_token()
                    .await
                    .map_err(ModelError::from)?,
            )
        } else {
            None
        };
        let without_usage = || {
            let mut body = request.clone();
            body.as_object_mut()
                .expect("model request object")
                .remove("stream_options");
            body
        };
        let mut retried_auth = false;
        let mut include_usage = self.request_chat_usage.load(Ordering::Relaxed);
        loop {
            let mut response = if self.protocol == Protocol::ChatCompletions && !include_usage {
                self.stream_request(&without_usage(), token.as_deref())
                    .send()
                    .await
            } else {
                self.stream_request(request, token.as_deref()).send().await
            }
            .map_err(|error| ModelError::transport(error, "连接模型服务失败"))?;
            let status = response.status();
            if status.is_success() {
                return Ok(response);
            }
            if let Some(account) = &self.chatgpt_account
                && crate::providers::chatgpt::retry_auth(status, retried_auth).map_err(ModelError::from)?
            {
                drop(response);
                retried_auth = true;
                token = Some(crate::providers::chatgpt::access_for(
                    &account.database, account.provider_id, token.as_deref(),
                ).await.map_err(ModelError::from)?);
                continue;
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

    pub(crate) async fn stream_with_runtime(
        &self,
        runtime: Option<&Value>,
        usage: &mut TokenUsage,
        delta: impl FnMut(StreamDelta<'_>),
    ) -> Result<Round, ModelError> {
        let Some(runtime) = runtime else { return self.stream_with_summary(usage, delta).await };
        let mut body = self.body.clone();
        let note = runtime_note(runtime);
        let input = body[self.input_field()].as_array_mut().expect("model input");
        if let Some(message) = input.iter_mut().rev().find(|message| message["role"] == "user") {
            // Keep the earlier request prefix and tool-call/result ordering intact.
            let key = if self.protocol == Protocol::Gemini { "parts" } else { "content" };
            if let Some(text) = message[key].as_str() {
                message[key] = json!(format!("{text}\n\n{note}"));
            } else if let Some(parts) = message[key].as_array_mut() {
                if matches!(self.protocol, Protocol::Anthropic | Protocol::Gemini) {
                    parts.extend(native::text_parts(self.protocol, &note));
                } else {
                    let kind = if self.protocol == Protocol::Responses { "input_text" } else { "text" };
                    parts.push(json!({"type":kind,"text":note}));
                }
            }
        }
        self.stream_body(&body, usage, delta).await
    }

    async fn stream_body(
        &self,
        body: &Value,
        usage: &mut TokenUsage,
        mut delta: impl FnMut(StreamDelta<'_>),
    ) -> Result<Round, ModelError> {
        if self.model_config["serviceProfile"] == "github-copilot" {
            #[cfg(feature = "copilot")]
            return copilot::infer(&self.model_config["copilotAccount"], body, usage, delta).await;
            #[cfg(not(feature = "copilot"))]
            return Err("当前运行环境未启用 GitHub Copilot SDK".into());
        }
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

#[cfg(test)]
mod request_tests {
    use super::*;

    #[test]
    fn meter_distinguishes_exhausted_from_unconfigured() {
        let mut state = json!({"estimatedTokens":420,"window":0,"usage":{"totalTokens":0},
            "elapsedMs":12,"remainingBudget":null});
        assert_eq!(runtime_note(&state), "[AIClaw context≈420 elapsed=12ms]");
        state["remainingBudget"] = json!({"tokens":0,"timeMs":0});
        state["usage"]["totalTokens"] = json!(101);
        state["window"] = json!(4096);
        assert_eq!(runtime_note(&state), "[AIClaw context≈420/4096 used=101 tokens elapsed=12ms remaining=0 tokens timeLeft=0ms]");
    }

    #[test]
    fn estimates_follow_request_mutations_on_all_protocols() {
        for protocol in ["chat-completions", "responses", "anthropic-messages", "gemini"] {
            let config = json!({"model":"fixture","baseUrl":"http://localhost/v1","apiProtocol":protocol});
            let mut model = ChatModel::prepare(&config, vec![], None, true, vec![]).unwrap();
            let check = |model: &ChatModel| {
                assert!(model.estimated.get().is_none());
                assert_eq!(model.estimate(), crate::context::estimate_value(&model.body));
                assert_eq!(model.estimated.get(), Some(&model.estimate()));
            };
            check(&model);
            let original = model.body.clone();
            let input = model.summary_input().clone();
            model.replace_tools(vec![crate::context::archive_definition()]);
            check(&model);
            assert!(model.enable_checkpoints());
            check(&model);
            assert!(!model.enable_checkpoints());
            assert!(model.estimated.get().is_some());
            assert_eq!(model.summary_input(), &input);
            model.append_agent_mail("new mail");
            assert_ne!(model.summary_input(), &input);
            check(&model);
            model.install_checkpoint(original);
            check(&model);
        }
    }

    #[test]
    fn checkpoint_schema_upgrades_visible_controls_only() {
        for protocol in ["chat-completions", "responses", "anthropic-messages", "gemini"] {
            let config = json!({"model":"fixture","baseUrl":"http://localhost/v1","apiProtocol":protocol});
            let mut model = ChatModel::prepare(&config, vec![], None, true, vec![]).unwrap();
            model.replace_tools(vec![crate::tool_output::definition()]);
            assert!(!model.enable_checkpoints());
            model.replace_tools(vec![crate::context::archive_definition()]);
            assert!(model.enable_checkpoints(), "{protocol}");
            assert!(!model.enable_checkpoints());
            let upgraded = model.body["tools"].clone();
            model.replace_tools(vec![crate::context::checkpoint_definition()]);
            assert_eq!(model.body["tools"], upgraded);
        }
        let note = runtime_note(&json!({"estimatedTokens":750,"window":1000,"checkpointSuggested":true}));
        assert!(note.contains("context_archive checkpoint"));
    }

    #[test]
    fn responses_controls_survive_compaction() {
        let config = json!({"model":"fixture", "baseUrl":"http://localhost/v1", "apiProtocol":"responses",
            "reasoningExplicit":true, "reasoningEffort":"high"});
        let mut client = ChatModel::prepare(&config, vec![], None, true, vec![]).unwrap();
        let options = crate::runtime::RunOptions {
            verbosity: Some("low".into()),
            summary: Some("detailed".into()),
            service_tier: Some("priority".into()),
            ..Default::default()
        };
        client.apply_run_options(&options, &Value::Null).unwrap();
        let body = client.compacted_body(vec![]).unwrap();
        assert_eq!(
            body["reasoning"],
            json!({"effort":"high","summary":"detailed"})
        );
        assert_eq!(body["service_tier"], "priority");
        assert_eq!(body["text"]["verbosity"], "low");
    }

    #[test]
    fn vertex_requests_use_bearer_auth_and_the_expected_provider_routes() {
        for (profile, protocol, path, model, suffix) in [
            (
                "vertex",
                "chat-completions",
                "/endpoints/openapi",
                "google/gemini-fixture",
                "/endpoints/openapi/chat/completions",
            ),
            (
                "vertex-claude",
                "anthropic-messages",
                "",
                "claude-fixture",
                "/publishers/anthropic/models/claude-fixture:streamRawPredict",
            ),
        ] {
            let base = format!(
                "https://aiplatform.googleapis.com/v1/projects/fixture-project/locations/global{path}"
            );
            let config = json!({"serviceProfile": profile, "apiProtocol": protocol, "baseUrl": base, "model": model});
            let client = ChatModel::prepare(&config, vec![], None, false, vec![]).unwrap();
            let request = client
                .stream_request(&client.body, Some("vertex-fixture-token"))
                .build()
                .unwrap();
            assert_eq!(
                request.url().path(),
                format!("/v1/projects/fixture-project/locations/global{suffix}")
            );
            assert_eq!(
                request.headers()["authorization"],
                "Bearer vertex-fixture-token"
            );
            assert!(!request.headers().contains_key("x-api-key"));
            let body: Value =
                serde_json::from_slice(request.body().unwrap().as_bytes().unwrap()).unwrap();
            if profile == "vertex-claude" {
                assert_eq!(body["anthropic_version"], "vertex-2023-10-16");
                assert!(body.get("model").is_none());
            } else {
                assert_eq!(body["model"], model);
            }
            let mut invalid = config;
            invalid["baseUrl"] =
                json!(base.replace("aiplatform.googleapis.com", "untrusted.example"));
            assert!(ChatModel::prepare(&invalid, vec![], None, false, vec![]).is_err());
        }
    }
}
