use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    time::Duration,
};

use chrono::Utc;
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde_json::{Map, Value, json};
use url::Url;

use super::{Provider, merge_capabilities, mutations, open, open_credential, read_provider};

const MAX_CATALOG_BYTES: usize = 4 * 1024 * 1024;

struct CatalogRequest {
    credential: String,
    protocol: String,
    endpoint: Url,
}

pub(crate) async fn fetch(app_db: Option<PathBuf>, id: i64) -> Result<Value, String> {
    let path = app_db.ok_or("模型服务配置库未启用")?;
    let db = path.clone();
    let prepared = tokio::task::spawn_blocking(move || {
        let provider = load_provider(&db, id)?;
        if provider.kind == "chatgpt-plan" {
            return Ok::<_, String>(None);
        }
        let request = catalog_request(&db, &provider)?;
        let identity = request.credential.clone();
        Ok(Some((provider, request, identity)))
    })
    .await
    .map_err(|_| "读取模型服务配置失败")??;
    let (provider, identity, (models, caps)) = match prepared {
        Some((provider, request, identity)) => (provider, identity, request.list().await?),
        None => {
            let mut rejected = None;
            loop {
                let token = super::chatgpt::access_for(&path, id, rejected.as_deref()).await?;
                let db = path.clone();
                // Refresh can rotate the stored account. Bind cache writes to that snapshot.
                let (current, request, identity) = tokio::task::spawn_blocking(move || {
                    let current = load_provider(&db, id)?;
                    if current.kind != "chatgpt-plan" {
                        return Err("ChatGPT 渠道已变化，请重新刷新".to_owned());
                    }
                    let identity = open_credential(&db, &current.stored_key)?;
                    let request = chatgpt_catalog(&identity, token)?;
                    Ok((current, request, identity))
                })
                .await
                .map_err(|_| "读取 ChatGPT 账号失败")??;
                let response = request.send().await?;
                if super::chatgpt::retry_auth(response.status(), rejected.is_some())? {
                    rejected = Some(request.credential);
                    continue;
                }
                break (
                    current,
                    identity,
                    CatalogRequest::decode(response, "chatgpt-plan").await?,
                );
            }
        }
    };
    tokio::task::spawn_blocking(move || cache(&path, provider, identity, models, caps))
        .await
        .map_err(|_| "保存模型能力缓存失败")?
}

pub(crate) async fn discover(draft: Value) -> Result<Value, String> {
    let base = draft["baseUrl"].as_str().unwrap_or_default().trim();
    let kind = draft["type"].as_str().unwrap_or_default().trim();
    if super::vertex::uses_adc(kind) {
        return Err("请手动添加 Google Cloud 项目中可用的模型 ID".into());
    }
    let local = mutations::local(kind);
    let credential = draft["apiKey"].as_str().unwrap_or_default().trim();
    let protocol = draft["apiProtocol"]
        .as_str()
        .filter(|value| !value.is_empty())
        .unwrap_or("chat-completions");
    mutations::validate_bailian(kind, base, Some(credential))?;
    let request = CatalogRequest::new(base, protocol, credential.into(), local)?;
    if !local && request.endpoint.scheme() != "https" {
        return Err("模型服务需要 HTTPS 地址".into());
    }
    if !local && credential.is_empty() {
        return Err("模型服务没有配置 Key".into());
    }
    let (models, capabilities) = request.list().await?;
    Ok(json!({"models":models,"capabilities":capabilities}))
}

impl CatalogRequest {
    fn new(base: &str, protocol: &str, credential: String, local: bool) -> Result<Self, String> {
        mutations::validate_endpoint(base, local)?;
        let mut endpoint = Url::parse(base).map_err(|_| "无效的模型服务地址")?;
        let path = endpoint.path().trim_end_matches('/');
        if !path.ends_with("/models") {
            endpoint.set_path(&format!("{path}/models"));
        }
        match protocol {
            "anthropic-messages" => {
                endpoint.query_pairs_mut().append_pair("limit", "1000");
            }
            "gemini" => {
                endpoint.query_pairs_mut().append_pair("pageSize", "1000");
            }
            "chat-completions" | "responses" => {}
            _ => return Err("不支持的模型清单协议".into()),
        }
        Ok(Self {
            endpoint,
            credential,
            protocol: protocol.into(),
        })
    }

    async fn list(&self) -> Result<(Vec<String>, Map<String, Value>), String> {
        Self::decode(self.send().await?, &self.protocol).await
    }

    async fn send(&self) -> Result<reqwest::Response, String> {
        self.http(Duration::from_secs(15))?
            .send()
            .await
            .map_err(|_| "拉取模型清单失败".into())
    }

    async fn decode(
        mut response: reqwest::Response,
        protocol: &str,
    ) -> Result<(Vec<String>, Map<String, Value>), String> {
        if response.status() != reqwest::StatusCode::OK {
            return Err(format!(
                "拉取模型清单失败（HTTP {}）",
                response.status().as_u16()
            ));
        }
        let raw = read_catalog(&mut response, MAX_CATALOG_BYTES).await?;
        decode_catalog(&raw, protocol)
    }

    fn http(&self, timeout: Duration) -> Result<reqwest::RequestBuilder, String> {
        let client = crate::http_client::builder()
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| "无法初始化模型 HTTP 客户端")?;
        let mut http = client
            .get(self.endpoint.clone())
            .header("accept", "application/json");
        match self.protocol.as_str() {
            "anthropic-messages" => {
                let version = if self.endpoint.host_str() == Some("api.anthropic.com") {
                    "2026-10-21"
                } else {
                    "2023-06-01"
                };
                http = http.header("anthropic-version", version);
                if !self.credential.is_empty() {
                    http = http.header("x-api-key", &self.credential);
                }
            }
            "gemini" => {
                if !self.credential.is_empty() {
                    http = http.header("x-goog-api-key", &self.credential);
                }
            }
            _ => {
                if !self.credential.is_empty() {
                    http = http.bearer_auth(&self.credential);
                }
            }
        }
        Ok(http)
    }
}

async fn read_catalog(response: &mut reqwest::Response, limit: usize) -> Result<Vec<u8>, String> {
    let mut raw = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| "读取模型清单失败")? {
        if raw.len() + chunk.len() > limit {
            return Err("模型清单超过大小限制".into());
        }
        raw.extend_from_slice(&chunk);
    }
    Ok(raw)
}

pub(crate) async fn diagnose(app_db: Option<PathBuf>, id: i64, model: &str) -> String {
    let Some(path) = app_db.filter(|_| id > 0) else {
        return "FAIL configuration: Select a configured model provider first; no requests sent."
            .into();
    };
    let Ok(Ok((_, request))) = tokio::task::spawn_blocking(move || prepare(&path, id)).await else {
        return "FAIL configuration: Cannot resolve the configured provider and API key; no requests sent.".into();
    };
    let Ok(http) = request.http(Duration::from_secs(10)) else {
        return "FAIL configuration: Cannot construct a request; no requests sent.".into();
    };
    let mut report = String::from(
        "Scope: Configured provider model catalog only. Redirects are disabled. No generation request.\n",
    );
    let start = std::time::Instant::now();
    let mut response = match http.send().await {
        Ok(response) => response,
        Err(error) => {
            report.push_str(if error.is_timeout() {
                "FAIL HTTP: Request timed out."
            } else if error.is_connect() {
                "FAIL connection: Check DNS, network, proxy and TLS settings."
            } else {
                "FAIL HTTP: The catalog request did not complete."
            });
            return report;
        }
    };
    let status = response.status();
    report.push_str(&format!(
        "HTTP {} ({} ms)\n",
        status.as_u16(),
        start.elapsed().as_millis()
    ));
    let result = match status.as_u16() {
        401 | 403 => "FAIL authentication: Provider rejected credentials or access.",
        404 | 405 => "UNKNOWN catalog: The endpoint does not offer a model list.",
        300..=399 => "FAIL redirect: Not followed.",
        429 => "FAIL rate limit: The provider limited this request.",
        _ if !status.is_success() => "FAIL provider: Non-success HTTP response.",
        _ => match read_catalog(&mut response, 1024 * 1024)
            .await
            .and_then(|body| decode_catalog(&body, &request.protocol))
        {
            Ok(_) if model.trim().is_empty() => "PASS HTTP: Model catalog received.",
            Ok((models, _)) if models.iter().any(|candidate| candidate == model) => {
                "PASS model: Configured model appears in the catalog."
            }
            Ok(_) => "UNKNOWN model: Configured model is absent from the catalog.",
            Err(_) => "UNKNOWN catalog: Response is incomplete, too large or not a model list.",
        },
    };
    report.push_str(result);
    report
}

fn load_provider(path: &Path, id: i64) -> Result<Provider, String> {
    let connection = open(path)?;
    let provider = connection
        .query_row("SELECT * FROM providers WHERE id=?", [id], read_provider)
        .optional()
        .map_err(|_| "读取模型服务配置失败")?
        .ok_or("模型服务不存在")?;
    if !provider.enabled {
        return Err("模型服务已停用".into());
    }
    Ok(provider)
}

fn prepare(path: &Path, id: i64) -> Result<(Provider, CatalogRequest), String> {
    let provider = load_provider(path, id)?;
    let request = catalog_request(path, &provider)?;
    Ok((provider, request))
}

// Send only the short-lived access token to the fixed account resource.
fn chatgpt_catalog(identity: &str, token: String) -> Result<CatalogRequest, String> {
    let account: super::chatgpt::Account =
        serde_json::from_str(identity).map_err(|_| "请在模型服务中重新连接 ChatGPT")?;
    if token.is_empty() || account.access_token != token {
        return Err("ChatGPT 渠道已变化，请重新刷新".into());
    }
    CatalogRequest::new(super::chatgpt::RESOURCE, "responses", token, false)
}

fn catalog_request(path: &Path, provider: &Provider) -> Result<CatalogRequest, String> {
    if provider.kind == "github-copilot" {
        return Err("请在 GitHub Copilot 渠道中刷新订阅模型".into());
    }
    if provider.kind == "chatgpt-plan" {
        return Err("请在 ChatGPT 渠道中刷新订阅模型".into());
    }
    if super::vertex::uses_adc(&provider.kind) {
        return Err("请手动添加 Google Cloud 项目中可用的模型 ID".into());
    }
    let credential = open_credential(path, &provider.stored_key)?;
    if credential.trim().is_empty() && !provider.is_local() {
        return Err("模型服务没有配置 Key".into());
    }
    let route = provider.route("", Some(&credential));
    let protocol = route["apiProtocol"].as_str().unwrap_or("");
    let base = if provider.base_url.trim().is_empty() {
        provider.default_endpoint(protocol)
    } else {
        provider.base_url.trim()
    };
    mutations::validate_bailian(&provider.kind, base, Some(&credential))?;
    CatalogRequest::new(base, protocol, credential, provider.is_local())
}

fn cache(
    path: &Path,
    previous: Provider,
    credential: String,
    models: Vec<String>,
    caps: Map<String, Value>,
) -> Result<Value, String> {
    let mut db = mutations::open_write(path, false)?;
    let sql_failure = |_| "保存模型能力缓存失败".to_owned();
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql_failure)?;
    let changed = || "模型服务配置已变化，请重新拉取模型清单".to_owned();
    let mut current = tx
        .query_row(
            "SELECT * FROM providers WHERE id=?",
            [previous.id],
            read_provider,
        )
        .optional()
        .map_err(sql_failure)?
        .ok_or_else(changed)?;
    let current_key = open_credential(path, &current.stored_key).map_err(|_| changed())?;
    if current != previous || current_key != credential {
        return Err(changed());
    }
    mutations::ensure_columns(&tx)?;
    let mut metadata = current.catalog_metadata(&current_key);
    metadata["models"] = json!(caps);
    metadata["fetchedAt"] = json!(Utc::now().timestamp_millis());
    if current.kind == "chatgpt-plan" {
        // Commit the list and its timestamp together. Preserve local marks and ordering.
        let mut known = current
            .models
            .iter()
            .map(|entry| mutations::split_model(entry).0.to_lowercase())
            .collect::<BTreeSet<_>>();
        current.models.extend(
            models
                .iter()
                .filter(|name| known.insert(name.to_lowercase()))
                .cloned(),
        );
        metadata["subscriptionFetchedAt"] = metadata["fetchedAt"].clone();
        tx.execute(
            "UPDATE providers SET model_metadata=?, models=? WHERE id=?",
            params![
                metadata.to_string(),
                json!(current.models).to_string(),
                current.id
            ],
        )
    } else {
        tx.execute(
            "UPDATE providers SET model_metadata=? WHERE id=?",
            params![metadata.to_string(), current.id],
        )
    }
    .map_err(sql_failure)?;
    tx.commit().map_err(sql_failure)?;
    current.metadata = metadata;
    Ok(json!({"models":models,"capabilities":caps,"provider":current.public_view(path)}))
}

fn decode_catalog(raw: &[u8], protocol: &str) -> Result<(Vec<String>, Map<String, Value>), String> {
    let catalog: Value = serde_json::from_slice(raw).map_err(|_| "模型清单格式错误")?;
    let is_gemini = protocol == "gemini";
    let subscription = protocol == "chatgpt-plan" && catalog["models"].is_array();
    let entries = catalog[if is_gemini || subscription {
        "models"
    } else {
        "data"
    }]
    .as_array()
    .ok_or("响应缺少模型清单")?;
    let mut names = BTreeSet::new();
    let mut capabilities = Map::new();
    for entry in entries {
        if subscription
            && (entry["visibility"] != "list"
                || entry["supported_in_api"] == false
                || entry["allow_only_chatgpt_workspace_executor"] == true
                || entry["allow_only_codex_cloud_agent_orchestrator"] == true)
        {
            continue;
        }
        let field = if subscription {
            "slug"
        } else if is_gemini {
            "name"
        } else {
            "id"
        };
        let raw_name = entry[field].as_str().unwrap_or("");
        let name = if is_gemini {
            raw_name.strip_prefix("models/").unwrap_or(raw_name)
        } else {
            raw_name
        }
        .trim();
        if name.is_empty()
            || (protocol == "chatgpt-plan"
                && (name.len() > 160
                    || !name
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"-._".contains(&c))))
        {
            continue;
        }
        names.insert(name.to_owned());
        let mut mapped = Map::new();
        let mut evidence = Map::new();
        merge_capabilities(
            &mut mapped,
            &mut evidence,
            &entry["capabilities"],
            "endpoint",
        );
        let mut hints = json!({});
        if is_gemini {
            hints["contextWindow"] = entry["inputTokenLimit"].clone();
            insert_support(&mut hints, "reasoning", entry["thinking"].as_bool());
        } else {
            if protocol == "anthropic-messages" {
                hints["contextWindow"] = entry["max_input_tokens"].clone();
                insert_support(
                    &mut hints,
                    "vision",
                    entry["capabilities"]["image_input"]["supported"].as_bool(),
                );
                let effort = &entry["capabilities"]["effort"];
                insert_support(&mut hints, "reasoning", effort["supported"].as_bool());
                let supported: Vec<_> = ["low", "medium", "high", "xhigh", "max"]
                    .into_iter()
                    .filter(|level| effort[*level]["supported"] == true)
                    .collect();
                if !supported.is_empty() {
                    hints["reasoningEfforts"] = json!(supported.join(","));
                }
            }
            let window = if subscription {
                &entry["context_window"]
            } else {
                &entry["context_length"]
            };
            if window
                .as_u64()
                .is_some_and(|limit| limit > 0 && limit <= 100_000_000)
            {
                hints["contextWindow"] = window.clone();
            }
            hints["apiProtocol"] = entry["api_protocol"].clone();
            let levels = if subscription {
                &entry["supported_reasoning_levels"]
            } else {
                &entry["reasoning_efforts"]
            };
            if let Some(levels) = levels.as_array() {
                let levels = levels
                    .iter()
                    .filter_map(|level| level.as_str().or_else(|| level["effort"].as_str()))
                    .filter(|level| {
                        matches!(
                            *level,
                            "none"
                                | "minimal"
                                | "low"
                                | "medium"
                                | "high"
                                | "xhigh"
                                | "max"
                                | "ultra"
                        )
                    })
                    .collect::<Vec<_>>();
                if !levels.is_empty() {
                    hints["reasoningEfforts"] = json!(levels.join(","));
                }
            }
            if let Some(parameters) = entry["supported_parameters"].as_array() {
                insert_support(
                    &mut hints,
                    "tools",
                    Some(parameters.iter().any(|value| value == "tools")),
                );
                insert_support(
                    &mut hints,
                    "reasoning",
                    Some(
                        parameters
                            .iter()
                            .any(|value| value == "reasoning" || value == "reasoning_effort"),
                    ),
                );
            }
            let source = if subscription {
                entry
            } else {
                &entry["architecture"]
            };
            if let Some(modalities) = source["input_modalities"].as_array() {
                insert_support(
                    &mut hints,
                    "vision",
                    Some(modalities.iter().any(|value| value == "image")),
                );
                insert_support(
                    &mut hints,
                    "audioInput",
                    Some(modalities.iter().any(|value| value == "audio")),
                );
            }
        }
        merge_capabilities(&mut mapped, &mut evidence, &hints, "endpoint");
        if mapped
            .get("reasoning")
            .is_some_and(|value| value == "unsupported")
        {
            mapped.remove("reasoningEfforts");
        }
        if !mapped.is_empty() {
            capabilities.insert(name.into(), Value::Object(mapped));
        }
    }
    if protocol == "chatgpt-plan" && names.is_empty() {
        return Err("ChatGPT 未返回可用模型，已保留原清单".into());
    }
    Ok((names.into_iter().collect(), capabilities))
}

fn insert_support(hints: &mut Value, field: &str, supported: Option<bool>) {
    if let Some(supported) = supported {
        hints[field] = json!(if supported {
            "supported"
        } else {
            "unsupported"
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subscription_filters_hidden_and_restricted_models_and_extracts_capabilities() {
        let raw = json!({"models":[
            {"slug":"gpt-visible","visibility":"list","supported_in_api":true,
             "context_window":272000,"input_modalities":["text","image","audio"],
             "supported_reasoning_levels":[{"effort":"low"},{"effort":"high"}]},
            {"slug":"hidden","visibility":"hide"},
            {"slug":"workspace","visibility":"list","allow_only_chatgpt_workspace_executor":true},
            {"slug":"cloud","visibility":"list","allow_only_codex_cloud_agent_orchestrator":true},
            {"slug":"unsupported","visibility":"list","supported_in_api":false},
            {"slug":"bad#image","visibility":"list"}
        ]});
        let (models, caps) = decode_catalog(raw.to_string().as_bytes(), "chatgpt-plan").unwrap();
        assert_eq!(models, ["gpt-visible"]);
        assert_eq!(caps["gpt-visible"]["vision"], "supported");
        assert_eq!(caps["gpt-visible"]["audioInput"], "supported");
        assert_eq!(caps["gpt-visible"]["contextWindow"], 272000);
        assert_eq!(caps["gpt-visible"]["reasoningEfforts"], "low,high");
        assert!(decode_catalog(br#"{"models":[]}"#, "chatgpt-plan").is_err());
        assert!(decode_catalog(raw.to_string().as_bytes(), "responses").is_err());
        assert_eq!(
            decode_catalog(br#"{"data":[{"id":"api-model"}]}"#, "chatgpt-plan")
                .unwrap()
                .0,
            ["api-model"]
        );
    }

    #[test]
    fn subscription_cache_merges_once_and_survives_token_rotation() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("app.db");
        let mut account = json!({"client_id":"fixture","subject":"account-id","label":"account",
            "id_token":"id","access_token":"access","refresh_token":"refresh","expires_at":0});
        let initial = mutations::save_account_provider(
            &path,
            json!({
                "name":"ChatGPT","type":"chatgpt-plan","baseUrl":super::super::chatgpt::RESOURCE,
                "apiProtocol":"responses","apiKey":account.to_string(),"models":[]
            }),
            false,
        )
        .unwrap();
        let id = initial["id"].as_i64().unwrap();
        assert_eq!(initial["models"][0], "gpt-6.3-astra");
        assert!(initial["subscriptionFetchedAt"].is_null());
        mutations::update(
            Some(&path),
            json!({"id":id,"models":["custom#vision@8192","manual"]}),
        )
        .unwrap();
        let raw = br#"{"models":[{"slug":"custom","visibility":"list"},{"slug":"new","visibility":"list","context_window":32768}]}"#;
        for _ in 0..2 {
            let (names, caps) = decode_catalog(raw, "chatgpt-plan").unwrap();
            let result = cache(
                &path,
                load_provider(&path, id).unwrap(),
                account.to_string(),
                names,
                caps,
            )
            .unwrap();
            assert_eq!(
                result["provider"]["models"],
                json!(["custom#vision@8192", "manual", "new"])
            );
            assert!(
                result["provider"]["subscriptionFetchedAt"]
                    .as_i64()
                    .unwrap()
                    > 0
            );
        }
        account["access_token"] = json!("rotated");
        let updated = mutations::save_account_provider(
            &path,
            json!({
                "id":id,"type":"chatgpt-plan","baseUrl":super::super::chatgpt::RESOURCE,
                "apiProtocol":"responses","apiKey":account.to_string()
            }),
            true,
        )
        .unwrap();
        assert_eq!(
            updated["modelRoutes"]["new"]["capabilities"]["contextWindow"],
            32768
        );
        assert!(!updated.to_string().contains("rotated"));
        let resolved =
            super::super::resolve(Some(&path), &json!({"providerId":id,"model":"new"})).unwrap();
        assert_eq!(resolved.config["capabilities"]["contextWindow"], 32768);
        let previous = load_provider(&path, id).unwrap();
        mutations::update(Some(&path), json!({"id":id, "models":["manual-edit"]})).unwrap();
        assert!(
            cache(
                &path,
                previous,
                account.to_string(),
                vec!["stale".into()],
                Map::new()
            )
            .is_err()
        );
        assert_eq!(load_provider(&path, id).unwrap().models, ["manual-edit"]);
    }

    #[test]
    fn chatgpt_catalog_binds_only_the_current_access_token_to_the_account_resource() {
        let identity = json!({
            "client_id":"fixture","subject":"id","label":"account","expires_at":0,
            "id_token":"id-secret","access_token":"access","refresh_token":"refresh-secret"
        })
        .to_string();
        assert!(chatgpt_catalog(&identity, "stale".into()).is_err());
        let request = chatgpt_catalog(&identity, "access".into()).unwrap();
        let http = request
            .http(Duration::from_secs(1))
            .unwrap()
            .build()
            .unwrap();
        assert_eq!(http.url().as_str(), "https://api.openai.com/v1/models");
        assert_eq!(http.headers()["authorization"], "Bearer access");
        assert!(http.body().is_none());
    }

    #[tokio::test]
    async fn network_diagnostics_only_probes_the_configured_catalog() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let temp = tempfile::tempdir().unwrap();
        let database = temp.path().join("app.db");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
        let before = crate::providers::create(
            Some(&database),
            json!({
                "name":"Fixture","type":"ollama","baseUrl":endpoint,
                "models":["fixture"],"enabled":true,
            }),
        )
        .unwrap();
        let id = before["id"].as_i64().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let mut request = String::new();
            stream.read_line(&mut request).await.unwrap();
            assert_eq!(request.trim_end(), "GET /v1/models HTTP/1.1");
            loop {
                request.clear();
                if stream.read_line(&mut request).await.unwrap() == 0 || request == "\r\n" {
                    break;
                }
            }
            let body = r#"{"data":[{"id":"fixture","private":"opaque-not-for-report"}]}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream
                .get_mut()
                .write_all(response.as_bytes())
                .await
                .unwrap();
        });
        let result = diagnose(Some(database), id, "fixture").await;
        assert!(result.contains("PASS model:"), "{result}");
        assert!(!result.contains("opaque-not-for-report"));
        server.await.unwrap();
    }

    #[test]
    fn native_catalogs_extract_explicit_model_capabilities() {
        let (names, capabilities) = decode_catalog(
            br#"{
            "data": [{"id":"claude","max_input_tokens":200000,"capabilities":{
                "image_input":{"supported":true},
                "effort":{"supported":true,"low":{"supported":true},"max":{"supported":false}}
            }}]
        }"#,
            "anthropic-messages",
        )
        .unwrap();
        assert_eq!(names, ["claude"]);
        assert_eq!(
            capabilities["claude"],
            json!({
                "contextWindow":200000,"vision":"supported","reasoning":"supported","reasoningEfforts":"low"
            })
        );
        let (names, capabilities) = decode_catalog(
            br#"{
            "models":[
                {"name":"models/gemini","inputTokenLimit":1000000,"thinking":false},
                {"name":"models/unknown"}
            ]
        }"#,
            "gemini",
        )
        .unwrap();
        assert_eq!(names, ["gemini", "unknown"]);
        assert_eq!(
            capabilities["gemini"],
            json!({"contextWindow":1000000,"reasoning":"unsupported"})
        );
        assert!(!capabilities.contains_key("unknown"));
    }
}
