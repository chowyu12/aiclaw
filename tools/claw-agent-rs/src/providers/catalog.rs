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
    let (provider, request) = tokio::task::spawn_blocking(move || prepare(&db, id))
        .await
        .map_err(|_| "读取模型服务配置失败")??;
    let (models, caps) = request.list().await?;
    tokio::task::spawn_blocking(move || cache(&path, provider, request.credential, models, caps))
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
        let mut response = self
            .http(Duration::from_secs(15))?
            .send()
            .await
            .map_err(|_| "拉取模型清单失败")?;
        if response.status() != reqwest::StatusCode::OK {
            return Err(format!(
                "拉取模型清单失败（HTTP {}）",
                response.status().as_u16()
            ));
        }
        let raw = read_catalog(&mut response, MAX_CATALOG_BYTES).await?;
        decode_catalog(&raw, &self.protocol)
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

fn prepare(path: &Path, id: i64) -> Result<(Provider, CatalogRequest), String> {
    let connection = open(path)?;
    let provider = connection
        .query_row("SELECT * FROM providers WHERE id=?", [id], read_provider)
        .optional()
        .map_err(|_| "读取模型服务配置失败")?
        .ok_or("模型服务不存在")?;
    if !provider.enabled {
        return Err("模型服务已停用".into());
    }
    if provider.kind == "github-copilot" {
        return Err("请在 GitHub Copilot 渠道中刷新订阅模型".into());
    }
    if provider.kind == "chatgpt-plan" {
        return Err("请在 ChatGPT 渠道中手动添加订阅可用的模型 ID".into());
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
    let request = CatalogRequest::new(base, protocol, credential, provider.is_local())?;
    Ok((provider, request))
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
    tx.execute(
        "UPDATE providers SET model_metadata=? WHERE id=?",
        params![metadata.to_string(), current.id],
    )
    .map_err(sql_failure)?;
    tx.commit().map_err(sql_failure)?;
    current.metadata = metadata;
    Ok(json!({"models":models,"capabilities":caps,"provider":current.public_view(path)}))
}

fn decode_catalog(raw: &[u8], protocol: &str) -> Result<(Vec<String>, Map<String, Value>), String> {
    let catalog: Value = serde_json::from_slice(raw).map_err(|_| "模型清单格式错误")?;
    let is_gemini = protocol == "gemini";
    let entries = catalog[if is_gemini { "models" } else { "data" }]
        .as_array()
        .ok_or("响应缺少模型清单")?;
    let mut names = BTreeSet::new();
    let mut capabilities = Map::new();
    for entry in entries {
        let field = if is_gemini { "name" } else { "id" };
        let raw_name = entry[field].as_str().unwrap_or("");
        let name = if is_gemini {
            raw_name.strip_prefix("models/").unwrap_or(raw_name)
        } else {
            raw_name
        }
        .trim();
        if name.is_empty() {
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
            if entry["context_length"]
                .as_u64()
                .is_some_and(|limit| limit > 0 && limit <= 100_000_000)
            {
                hints["contextWindow"] = entry["context_length"].clone();
            }
            hints["apiProtocol"] = entry["api_protocol"].clone();
            if let Some(levels) = entry["reasoning_efforts"].as_array() {
                let levels = levels
                    .iter()
                    .filter_map(Value::as_str)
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
            if let Some(modalities) = entry["architecture"]["input_modalities"].as_array() {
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
