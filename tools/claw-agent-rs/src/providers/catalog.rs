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
    provider: Provider,
    credential: String,
    protocol: String,
    endpoint: Url,
}

pub(crate) async fn fetch(app_db: Option<PathBuf>, id: i64) -> Result<Value, String> {
    let path = app_db.ok_or("模型服务配置库未启用")?;
    let db = path.clone();
    let request = tokio::task::spawn_blocking(move || prepare(&db, id))
        .await
        .map_err(|_| "读取模型服务配置失败")??;
    let client = crate::http_client::builder()
        .timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| "无法初始化模型 HTTP 客户端")?;
    let mut http = client
        .get(request.endpoint.clone())
        .header("accept", "application/json");
    match request.protocol.as_str() {
        "anthropic-messages" => {
            let version = if request.endpoint.host_str() == Some("api.anthropic.com") {
                "2026-10-21"
            } else {
                "2023-06-01"
            };
            http = http.header("anthropic-version", version);
            if !request.credential.is_empty() {
                http = http.header("x-api-key", &request.credential);
            }
        }
        "gemini" => {
            if !request.credential.is_empty() {
                http = http.header("x-goog-api-key", &request.credential);
            }
        }
        _ => {
            if !request.credential.is_empty() {
                http = http.bearer_auth(&request.credential);
            }
        }
    }
    let mut response = http.send().await.map_err(|_| "拉取模型清单失败")?;
    if response.status() != reqwest::StatusCode::OK {
        return Err(format!(
            "拉取模型清单失败（HTTP {}）",
            response.status().as_u16()
        ));
    }
    let mut raw = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| "读取模型清单失败")? {
        if raw.len() + chunk.len() > MAX_CATALOG_BYTES {
            return Err("模型清单超过 4 MiB".into());
        }
        raw.extend_from_slice(&chunk);
    }
    let (models, caps) = decode_catalog(&raw, &request.protocol)?;
    tokio::task::spawn_blocking(move || cache(&path, request, models, caps))
        .await
        .map_err(|_| "保存模型能力缓存失败")?
}

fn prepare(path: &Path, id: i64) -> Result<CatalogRequest, String> {
    let connection = open(path)?;
    let provider = connection
        .query_row("SELECT * FROM providers WHERE id=?", [id], read_provider)
        .optional()
        .map_err(|_| "读取模型服务配置失败")?
        .ok_or("模型服务不存在")?;
    if !provider.enabled {
        return Err("模型服务已停用".into());
    }
    let credential = open_credential(path, &provider.stored_key)?;
    if credential.trim().is_empty() && !provider.is_local() {
        return Err("模型服务没有配置 Key".into());
    }
    let route = provider.route("", Some(&credential));
    let protocol = route["apiProtocol"].as_str().unwrap_or("").to_owned();
    let base = if provider.base_url.trim().is_empty() {
        provider.default_endpoint(&protocol)
    } else {
        provider.base_url.trim()
    };
    mutations::validate_endpoint(base, provider.is_local())?;
    let mut endpoint = Url::parse(base).map_err(|_| "无效的模型服务地址")?;
    let path = endpoint.path().trim_end_matches('/');
    if !path.ends_with("/models") {
        endpoint.set_path(&format!("{path}/models"));
    }
    match protocol.as_str() {
        "anthropic-messages" => {
            endpoint.query_pairs_mut().append_pair("limit", "1000");
        }
        "gemini" => {
            endpoint.query_pairs_mut().append_pair("pageSize", "1000");
        }
        "chat-completions" | "responses" => {}
        _ => return Err("不支持的模型清单协议".into()),
    }
    Ok(CatalogRequest {
        provider,
        credential,
        protocol,
        endpoint,
    })
}

fn cache(
    path: &Path,
    request: CatalogRequest,
    models: Vec<String>,
    caps: Map<String, Value>,
) -> Result<Value, String> {
    let mut db = mutations::open_write(path, false)?;
    let sql_failure = |_| "保存模型能力缓存失败".to_owned();
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql_failure)?;
    let previous = request.provider;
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
    if current.revision != previous.revision
        || current.base_url != previous.base_url
        || current.kind != previous.kind
        || current.manual != previous.manual
        || current.api_protocol != previous.api_protocol
        || !current.enabled
        || current.overrides != previous.overrides
        || current.capabilities != previous.capabilities
        || current.metadata != previous.metadata
        || current_key != request.credential
    {
        return Err(changed());
    }
    mutations::ensure_columns(&tx)?;
    let identity = current.catalog_identity(&current_key);
    let reusable = current.metadata["profile"] == current.profile()
        && current.metadata["baseUrl"] == current.base_url
        && current.metadata["identity"]
            .as_str()
            .is_none_or(|value| value.is_empty() || value == identity);
    let mut metadata = if reusable {
        current.metadata.clone()
    } else {
        json!({})
    };
    metadata["identity"] = json!(identity);
    metadata["profile"] = json!(current.profile());
    metadata["baseUrl"] = json!(current.base_url);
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
