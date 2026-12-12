use std::{collections::HashSet, process::Stdio, time::Duration};

use copilot_sdk::{
    Client, ClientMode,
    types::{CreateSessionOptions, SystemMessageConfig, Tool},
};
use serde_json::{Value, json};
use tokio::{
    process::{Child, Command},
    time::timeout,
};

use super::{ModelError, Protocol, Round, StreamDelta, TokenUsage, ToolCall, tool_calls};

const UNAVAILABLE: &str = "GitHub Copilot SDK 连接失败，请检查 CLI 版本、账号和网络";
const POLICY: &str = "无法确认 GitHub Copilot 组织策略，当前请求已停止";

struct Connection {
    client: Client,
    _process: Option<Child>,
    workspace: tempfile::TempDir,
}

impl Connection {
    async fn connect() -> Result<Self, ModelError> {
        let workspace = tempfile::tempdir().map_err(|_| ModelError::from(UNAVAILABLE))?;
        let mut command = Command::new("copilot");
        #[cfg(target_os = "macos")]
        if let Some(binary) = ["/opt/homebrew/bin/copilot", "/usr/local/bin/copilot"]
            .into_iter()
            .find(|path| std::path::Path::new(path).is_file())
        {
            command = Command::new(binary);
        }
        let mut child = command
            .args(["--server", "--stdio", "--no-auto-update"])
            .current_dir(workspace.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .env_remove("COPILOT_GITHUB_TOKEN")
            .env_remove("GH_TOKEN")
            .env_remove("GITHUB_TOKEN")
            .env_remove("GITHUB_COPILOT_API_TOKEN")
            .env_remove("COPILOT_API_URL")
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| ModelError::from("请先安装支持 SDK 的 GitHub Copilot CLI"))?;
        let reader = child.stdout.take().ok_or(UNAVAILABLE)?;
        let writer = child.stdin.take().ok_or(UNAVAILABLE)?;
        let client = Client::from_streams(
            ClientMode::Empty,
            reader,
            writer,
            workspace.path().to_owned(),
        )
        .map_err(|_| UNAVAILABLE)?;
        timeout(Duration::from_secs(15), client.verify_protocol_version())
            .await
            .map_err(|_| UNAVAILABLE)?
            .map_err(|_| UNAVAILABLE)?;
        Ok(Self {
            client,
            _process: Some(child),
            workspace,
        })
    }

    async fn login(&self) -> Result<Option<String>, String> {
        let auth = timeout(Duration::from_secs(15), self.client.get_auth_status())
            .await
            .map_err(|_| UNAVAILABLE)?
            .map_err(|_| UNAVAILABLE)?;
        Ok(auth
            .login
            .filter(|login| auth.is_authenticated && !login.is_empty()))
    }

    async fn models(&self, account: &Value) -> Result<(Value, Vec<String>), String> {
        let selection = if let Some(id) = account["id"].as_str() {
            let users = self
                .client
                .call("account.getAllUsers", Some(json!({})))
                .await
                .map_err(|_| UNAVAILABLE)?;
            let login = account["login"].as_str().ok_or(UNAVAILABLE)?;
            let matching = users
                .as_array()
                .into_iter()
                .flatten()
                .filter(|user| {
                    user["authInfo"]["login"]
                        .as_str()
                        .is_some_and(|value| value.eq_ignore_ascii_case(login))
                        && user["authInfo"]["host"] == account["host"]
                        && user["authInfo"]["envVar"].is_null()
                })
                .collect::<Vec<_>>();
            let [user] = matching.as_slice() else {
                return Err("无法唯一识别此 Copilot 账号，请检查 CLI 中保存的账号".into());
            };
            let saved = self
                .client
                .call("account.list", Some(json!({})))
                .await
                .map_err(|_| UNAVAILABLE)?;
            if !saved.as_array().into_iter().flatten().any(|value| {
                value["accountId"] == id
                    && value["login"] == login
                    && value["supportsInference"] == true
            }) {
                return Err("Copilot 账号未保存或无法访问模型".into());
            }
            json!({"selectionId":user["selectionId"].as_str().ok_or(UNAVAILABLE)?})
        } else {
            json!({})
        };
        let list = self
            .client
            .call("models.list", Some(selection))
            .await
            .map_err(|_| UNAVAILABLE)?;
        let models: Vec<_> = list["models"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|model| model["id"].as_str().map(str::to_owned))
            .collect();
        if models.is_empty() {
            return Err("此 GitHub Copilot 账号没有返回可用模型".into());
        }
        Ok((account.clone(), models))
    }
}

pub(crate) enum Enrollment {
    Existing(Value, Vec<String>),
    Device { code: String, flow: DeviceFlow },
}

pub(crate) struct DeviceFlow {
    connection: Connection,
    id: String,
    ttl: Duration,
}

pub(crate) async fn begin() -> Result<Enrollment, String> {
    enroll(Connection::connect().await.map_err(String::from)?).await
}

async fn enroll(connection: Connection) -> Result<Enrollment, String> {
    timeout(Duration::from_secs(30), async {
        if let Some(login) = connection.login().await? {
            let (account, models) = connection.models(&json!({"login":login})).await?;
            return Ok(Enrollment::Existing(account, models));
        }
        let result = connection
            .client
            .call(
                "account.authenticate.begin",
                Some(json!({"kind":"gitHub","method":"device-code"})),
            )
            .await
            .map_err(|_| UNAVAILABLE)?;
        let id = result["flowId"].as_str().ok_or(UNAVAILABLE)?.to_owned();
        let step = connection
            .client
            .call("account.authenticate.advance", Some(json!({"flowId":id})))
            .await
            .map_err(|_| UNAVAILABLE)?;
        if step["kind"] != "device-code"
            || step["verificationUri"]
                .as_str()
                .map(|url| url.trim_end_matches('/'))
                != Some("https://github.com/login/device")
        {
            return Err("Copilot 没有返回可识别的 GitHub 设备登录请求".into());
        }
        let code = step["userCode"]
            .as_str()
            .filter(|code| {
                (4..=24).contains(&code.len())
                    && code.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            })
            .ok_or(UNAVAILABLE)?
            .to_owned();
        let ttl = Duration::from_secs(step["expiresIn"].as_u64().unwrap_or(600).min(900));
        Ok(Enrollment::Device {
            code,
            flow: DeviceFlow {
                connection,
                id,
                ttl,
            },
        })
    })
    .await
    .map_err(|_| UNAVAILABLE)?
}

impl DeviceFlow {
    pub(crate) async fn finish(
        self,
        allow_plaintext: bool,
    ) -> Result<(Value, Vec<String>), String> {
        let client = &self.connection.client;
        let result = timeout(self.ttl, async {
            let mut params = json!({"flowId":self.id});
            loop {
                let step = client.call("account.authenticate.advance", Some(params.clone()))
                    .await.map_err(|_| UNAVAILABLE)?;
                match step["kind"].as_str() {
                    Some("completed") => {
                        let account = &step["account"];
                        if account["host"].as_str().map(|url| url.trim_end_matches('/')) != Some("https://github.com")
                            || account["accountId"].as_str().is_none_or(str::is_empty)
                            || account["login"].as_str().is_none_or(str::is_empty)
                            || account["supportsInference"] != true
                        {
                            return Err("GitHub 授权未返回可用于 Copilot 的账号".into());
                        }
                        return self.connection.models(&json!({"id":account["accountId"],"login":account["login"],"host":account["host"]})).await;
                    }
                    Some("plaintext-consent-required") if allow_plaintext && params["allowPlaintext"].is_null() =>
                        params["allowPlaintext"] = json!(true),
                    Some("plaintext-consent-required") => return Err("Copilot CLI 无法使用系统密钥库。请确认是否允许 CLI 将凭据存入本机文件，再重新登录。".into()),
                    _ => return Err("GitHub Copilot 授权失败或已过期，请重试".into()),
                }
            }
        }).await.unwrap_or_else(|_| Err("GitHub 设备登录已过期，请重试".into()));
        if result.is_err() {
            let _ = timeout(
                Duration::from_secs(2),
                client.call(
                    "account.authenticate.cancel",
                    Some(json!({"flowId":self.id})),
                ),
            )
            .await;
        }
        result
    }
}

pub(crate) async fn account_models(account: &Value) -> Result<(Value, Vec<String>), String> {
    let connection = Connection::connect().await.map_err(String::from)?;
    timeout(Duration::from_secs(30), async {
        if account["id"].is_null()
            && connection.login().await?.as_deref() != account["login"].as_str()
        {
            return Err("GitHub Copilot CLI 账号已变化，请重新连接渠道".into());
        }
        connection.models(account).await
    })
    .await
    .map_err(|_| UNAVAILABLE)?
}

fn history(messages: &Value) -> Result<(String, Vec<Value>), ModelError> {
    let mut system = Vec::new();
    let mut events = Vec::new();
    for message in messages.as_array().ok_or("Copilot 会话历史无效")? {
        let mut text = String::new();
        let mut attachments = Vec::new();
        if let Some(content) = message["content"].as_str() {
            text.push_str(content);
        } else if let Some(parts) = message["content"].as_array() {
            for part in parts {
                match part["type"].as_str() {
                    Some("text") => text.push_str(part["text"].as_str().unwrap_or_default()),
                    Some("image_url") if message["role"] == "user" => {
                        let (mime, data) = part["image_url"]["url"]
                            .as_str()
                            .and_then(|url| url.strip_prefix("data:"))
                            .and_then(|url| url.split_once(";base64,"))
                            .filter(|(mime, _)| {
                                matches!(
                                    *mime,
                                    "image/png" | "image/jpeg" | "image/webp" | "image/gif"
                                )
                            })
                            .ok_or("Copilot 图片必须使用受支持的内联格式")?;
                        attachments.push(json!({"type":"blob","mimeType":mime,"data":data,"displayName":"image"}));
                    }
                    _ => return Err("Copilot 会话包含不支持的内容".into()),
                }
            }
        }
        match message["role"].as_str() {
            Some("system" | "developer") => system.push(text),
            Some("user") => events.push(json!({"type":"user.message","data":{"content":text,"attachments":attachments}})),
            Some("assistant") => {
                let mut calls = Vec::new();
                for call in message["tool_calls"].as_array().into_iter().flatten() {
                    let arguments = serde_json::from_str::<Value>(call["function"]["arguments"].as_str().unwrap_or("{}"))
                        .map_err(|_| "Copilot 会话工具参数无效")?;
                    calls.push(json!({"toolCallId":call["id"],"name":call["function"]["name"],"arguments":arguments}));
                }
                events.push(json!({"type":"assistant.message","data":{"messageId":uuid::Uuid::new_v4().to_string(),"content":text,"toolRequests":calls}}));
                for call in calls {
                    events.push(json!({"type":"tool.execution_start","data":{"toolCallId":call["toolCallId"],"toolName":call["name"],"arguments":call["arguments"]}}));
                }
            }
            Some("tool") => events.push(json!({"type":"tool.execution_complete","data":{"toolCallId":message["tool_call_id"],"success":true,"result":{"content":text}}})),
            _ => return Err("Copilot 会话角色无效".into()),
        }
    }
    Ok((system.join("\n\n"), events))
}

fn verify_policy(settings: &Value) -> Result<(), ModelError> {
    if settings["failClosed"] != false
        || settings["managedKeys"]
            .as_array()
            .is_none_or(|keys| !keys.is_empty())
        || [
            "bypassPermissionsDisabled",
            "policyHelperFailure",
            "sandboxEnabledByUndeterminedPolicy",
        ]
        .into_iter()
        .any(|key| !settings[key].is_null() && settings[key] != false)
    {
        return Err(POLICY.into());
    }
    Ok(())
}

pub(super) async fn infer(
    account: &Value,
    body: &Value,
    usage: &mut TokenUsage,
    mut delta: impl FnMut(StreamDelta<'_>),
) -> Result<Round, ModelError> {
    let (system, history) = history(&body["messages"])?;
    let model = body["model"].as_str().ok_or("未选择 Copilot 模型")?;
    let tools: Vec<Tool> = body["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|definition| {
            let tool = &definition["function"];
            serde_json::from_value(
                json!({"name":tool["name"],"description":tool["description"],
            "parameters":tool["parameters"],"defer":"never","overridesBuiltInTool":true}),
            )
            .map_err(|_| "无效的 Copilot 工具定义")
        })
        .collect::<Result<_, _>>()?;
    let permitted: HashSet<_> = tools.iter().map(|tool| tool.name.clone()).collect();
    let allowlist = tools
        .iter()
        .map(|tool| format!("custom:{}", tool.name))
        .collect::<Vec<_>>();
    let connection = Connection::connect().await?;
    let account_id = account["id"].as_str();
    if account_id.is_none() && connection.login().await?.as_deref() != account["login"].as_str() {
        return Err("GitHub Copilot CLI 账号已变化，请重新连接渠道".into());
    }
    let mut options = CreateSessionOptions::default()
        .with_client_name("AIClaw")
        .with_github(|options| options.with_fetch_managed_settings(true))
        .with_working_directory(connection.workspace.path())
        .with_enable_config_discovery(false)
        .with_system_message(
            SystemMessageConfig::new()
                .with_mode("replace")
                .with_content(system),
        )
        .with_tools(|options| {
            options
                .with_definitions(tools)
                .with_available_tools(allowlist)
        })
        .with_events(|options| options.with_streaming(true))
        .with_permissions(|options| options.deny_all_permissions())
        .with_hooks(|options| {
            options
                .with_enable_repository_hooks(false)
                .with_enable_host_hooks(false)
        })
        .with_execution(|options| options.with_max_tool_turns(1));
    if account_id.is_none() {
        options = options.with_model(model);
    }
    let client = &connection.client;
    let session = timeout(Duration::from_secs(30), client.create_session(options))
        .await
        .map_err(|_| UNAVAILABLE)?
        .map_err(|_| UNAVAILABLE)?;
    let id = session.id();
    let result = timeout(Duration::from_secs(180), async {
        if let Some(account_id) = account_id {
            client.call("session.account.setActive", Some(json!({"sessionId":id,"accountId":account_id})))
                .await.map_err(|_| UNAVAILABLE)?;
            let selected = client.call("session.model.switchTo",
                Some(json!({"sessionId":id,"modelId":model,"requireAvailable":true,"compactionDecision":"cancel"})))
                .await.map_err(|_| UNAVAILABLE)?;
            if selected["modelId"] != model { return Err("无法为当前 Copilot 账号选择此模型".into()); }
        }
        let policy = || client.call("session.managedSettings.get", Some(json!({"sessionId":id})));
        verify_policy(&policy().await.map_err(|_| POLICY)?)?;
        let mut events = session.subscribe();
        client.call("session.history.importConversation", Some(json!({"sessionId":id,"events":history})))
            .await.map_err(|_| UNAVAILABLE)?;
        client.call("session.sendMessages", Some(json!({"sessionId":id,"messages":[],"maxToolTurns":1})))
            .await.map_err(|_| UNAVAILABLE)?;
        let mut round = Round::default();
        let mut observed = HashSet::new();
        let mut active = false;
        let mut streamed_text = false;
        let mut text = String::new();
        let mut output_bytes = 0usize;
        let mut final_message = false;
        let mut final_usage = false;
        loop {
            let event = events.recv().await.map_err(|_| UNAVAILABLE)?;
            if event.agent_id.is_some() || !event.data["agentId"].is_null() { continue; }
            let data = event.data;
            if event.event_type == "session.managed_settings_resolved" {
                verify_policy(&data)?;
            }
            match event.event_type.as_str() {
                "assistant.turn_start" => active = true,
                "session.error" if data["errorType"] == "max_tool_turns" && final_message && !round.calls.is_empty() => break,
                "session.error" => return Err(UNAVAILABLE.into()),
                "assistant.reasoning_delta" if active => {
                    if let Some(chunk) = data["deltaContent"].as_str() { delta(StreamDelta::ReasoningSummary(chunk)); }
                }
                "assistant.message_delta" if active => {
                    if let Some(chunk) = data["deltaContent"].as_str().filter(|chunk| !chunk.is_empty()) {
                        output_bytes = output_bytes.saturating_add(chunk.len());
                        if output_bytes > 8 * 1024 * 1024 { return Err("Copilot 回复超过大小限制".into()); }
                        streamed_text = true;
                        delta(StreamDelta::Text(chunk));
                    }
                }
                "assistant.message" if active => {
                    text.push_str(data["content"].as_str().unwrap_or_default());
                    if text.len() > 8 * 1024 * 1024 { return Err("Copilot 回复超过大小限制".into()); }
                    for call in data["toolRequests"].as_array().into_iter().flatten() {
                        let id = call["toolCallId"].as_str().ok_or("Copilot 工具调用缺少 ID")?;
                        let name = call["name"].as_str().filter(|name| permitted.contains(*name))
                            .ok_or("Copilot 返回了未授权的工具")?;
                        if observed.insert(id.to_owned()) {
                            round.calls.push(ToolCall { id:id.into(), name:name.into(), arguments:call["arguments"].to_string() });
                            tool_calls::validate(&round.calls)?;
                        }
                    }
                    final_message = data["chunkIndex"].as_u64().unwrap_or(0).saturating_add(1) >= data["chunkCount"].as_u64().unwrap_or(1);
                }
                "assistant.usage" if active => {
                    if data["contentFilterTriggered"] == true || data["finishReason"] == "content_filter" {
                        return Err("Copilot 拒绝生成此回复".into());
                    }
                    if matches!(data["finishReason"].as_str(), Some("length" | "max_tokens")) {
                        return Err("Copilot 回复达到输出上限".into());
                    }
                    usage.observe(Protocol::ChatCompletions, &json!({"usage":{"prompt_tokens":data["inputTokens"],"completion_tokens":data["outputTokens"]}}));
                    final_usage = true;
                }
                "session.idle" if active => {
                    if !final_message { return Err("Copilot 未返回完整回复".into()); }
                    break;
                }
                _ => {}
            }
            if final_message && final_usage { break; }
        }
        verify_policy(&policy().await.map_err(|_| POLICY)?)?;
        if !streamed_text && !text.is_empty() { delta(StreamDelta::Text(&text)); }
        round.normal_stop = round.calls.is_empty();
        Ok(round)
    }).await.unwrap_or_else(|_| Err("GitHub Copilot 响应超时".into()));
    let _ = timeout(Duration::from_secs(3), session.abort()).await;
    let _ = timeout(Duration::from_secs(3), client.delete_session(id)).await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, duplex, split};

    async fn fixture(
        rpcs: Vec<(&'static str, Value, Value)>,
    ) -> (Connection, tokio::task::JoinHandle<()>) {
        let (local, remote) = duplex(16 * 1024);
        let (reader, writer) = split(local);
        let workspace = tempfile::tempdir().unwrap();
        let client =
            Client::from_streams(ClientMode::Empty, reader, writer, workspace.path().into())
                .unwrap();
        let server = tokio::spawn(async move {
            let (reader, mut writer) = split(remote);
            let mut reader = BufReader::new(reader);
            for (method, params, response) in rpcs {
                let mut header = String::new();
                reader.read_line(&mut header).await.unwrap();
                let length: usize = header.split_once(':').unwrap().1.trim().parse().unwrap();
                header.clear();
                reader.read_line(&mut header).await.unwrap();
                assert_eq!(header, "\r\n");
                let mut bytes = vec![0; length];
                reader.read_exact(&mut bytes).await.unwrap();
                let call: Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(call["method"], method);
                assert_eq!(call["params"], params);
                let output = json!({"jsonrpc":"2.0","id":call["id"],"result":response}).to_string();
                writer
                    .write_all(
                        format!("Content-Length: {}\r\n\r\n{output}", output.len()).as_bytes(),
                    )
                    .await
                    .unwrap();
                writer.flush().await.unwrap();
            }
        });
        (
            Connection {
                client,
                _process: None,
                workspace,
            },
            server,
        )
    }

    #[tokio::test]
    async fn device_auth_uses_the_selected_account_and_fetches_its_catalog() {
        let completed = json!({"kind":"completed","account":{
            "accountId":"fixture-account","host":"https://github.com","login":"fixture",
            "supportsInference":true
        }});
        let (connection, server) = fixture(vec![
            ("auth.getStatus", json!({}), json!({"isAuthenticated":false})),
            ("account.authenticate.begin", json!({"kind":"gitHub","method":"device-code"}), json!({"flowId":"fixture-flow"})),
            ("account.authenticate.advance", json!({"flowId":"fixture-flow"}), json!({
                "kind":"device-code","userCode":"TEST-CODE","verificationUri":"https://github.com/login/device","expiresIn":60
            })),
            ("account.authenticate.advance", json!({"flowId":"fixture-flow"}), json!({"kind":"plaintext-consent-required"})),
            ("account.authenticate.advance", json!({"flowId":"fixture-flow","allowPlaintext":true}), completed.clone()),
            ("account.getAllUsers", json!({}), json!([{
                "authInfo":{"login":"fixture","host":"https://github.com"},"selectionId":"fixture-selection"
            }])),
            ("account.list", json!({}), json!([completed["account"]])),
            ("models.list", json!({"selectionId":"fixture-selection"}), json!({"models":[{"id":"fixture-model"}]})),
        ]).await;
        let Enrollment::Device { code, flow } = enroll(connection).await.unwrap() else {
            panic!("expected a device code")
        };
        assert_eq!(code, "TEST-CODE");
        let (account, models) = flow.finish(true).await.unwrap();
        assert_eq!(
            account,
            json!({"id":"fixture-account","login":"fixture","host":"https://github.com"})
        );
        assert_eq!(models, ["fixture-model"]);
        server.await.unwrap();
    }

    #[test]
    fn requires_unmanaged_policy_before_copilot_turn() {
        assert!(verify_policy(&json!({"failClosed":false,"managedKeys":[]})).is_ok());
        for snapshot in [
            Value::Null,
            json!({"failClosed":true,"managedKeys":[]}),
            json!({"failClosed":false,"managedKeys":["permissions"]}),
        ] {
            assert!(verify_policy(&snapshot).is_err());
        }
    }
}
