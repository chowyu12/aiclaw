use std::time::Duration;

use serde_json::{Value, json};
use url::Url;

const MAX_EVENT_BYTES: usize = 4 * 1024 * 1024;

pub(crate) struct ChatModel {
    client: reqwest::Client,
    endpoint: Url,
    key: Option<String>,
    body: Value,
}

impl ChatModel {
    pub(crate) fn prepare(
        model: &Value,
        messages: Vec<Value>,
        key: Option<String>,
    ) -> Result<Self, String> {
        if model["providerId"].as_i64().unwrap_or_default() > 0 {
            return Err("此 Rust 内核尚未接入模型服务配置库".into());
        }
        let protocol = model["apiProtocol"].as_str().unwrap_or("");
        if !matches!(protocol, "" | "chat-completions") {
            return Err(format!("此 Rust 内核尚未接入模型协议 {protocol}"));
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
        let path = endpoint.path().trim_end_matches('/');
        if !path.ends_with("/chat/completions") {
            endpoint.set_path(&format!("{path}/chat/completions"));
        }
        let key = key.filter(|key| !key.trim().is_empty());
        if key.is_none()
            && !matches!(
                endpoint.host(),
                Some(url::Host::Domain("localhost"))
                    | Some(url::Host::Ipv4(_))
                    | Some(url::Host::Ipv6(_))
            )
        {
            return Err("模型 Key 未配置".into());
        }
        if key.is_none()
            && !matches!(endpoint.host(), Some(url::Host::Domain("localhost")))
            && !endpoint.host().is_some_and(|host| match host {
                url::Host::Ipv4(addr) => addr.is_loopback() || addr.is_private(),
                url::Host::Ipv6(addr) => addr.is_loopback() || addr.is_unique_local(),
                _ => false,
            })
        {
            return Err("无密钥模型端点必须在本机或私有网络".into());
        }
        let mut body = json!({"model":model["model"],"messages":messages,"stream":true});
        for (source, target) in [
            ("temperature", "temperature"),
            ("maxTokens", "max_tokens"),
            ("reasoningEffort", "reasoning_effort"),
        ] {
            let value = &model[source];
            if !value.is_null() && value != "" && value != 0 {
                body[target] = value.clone();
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
                            return Ok(());
                        }
                        finished |= handle_event(&data, &mut delta)?;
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
