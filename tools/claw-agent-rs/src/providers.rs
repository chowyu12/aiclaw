use std::{path::Path, time::Duration};

use base64::{Engine, engine::general_purpose::STANDARD};
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, types::ValueRef};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use url::Url;

struct Provider {
    id: i64,
    name: String,
    kind: String,
    base_url: String,
    api_protocol: String,
    enabled: bool,
    stored_key: String,
    manual: bool,
    metadata: Value,
    overrides: Value,
    capabilities: Value,
    models: Vec<String>,
}

pub(crate) struct ResolvedModel {
    pub config: Value,
    pub credential: Option<String>,
    pub allow_keyless: bool,
}

pub(crate) fn resolve(app_db: Option<&Path>, config: &Value) -> Result<ResolvedModel, String> {
    let id = config["providerId"].as_i64().unwrap_or_default();
    if id <= 0 {
        return Ok(ResolvedModel {
            config: config.clone(),
            credential: std::env::var("AICLAW_LLM_KEY").ok(),
            allow_keyless: false,
        });
    }
    let path = app_db.ok_or("模型服务配置库未启用")?;
    let connection = open(path)?;
    let provider = connection
        .query_row("SELECT * FROM providers WHERE id = ?", [id], read_provider)
        .optional()
        .map_err(|_| "读取模型服务配置失败")?
        .ok_or_else(|| format!("模型服务不存在（id={id}）"))?;
    if !provider.enabled {
        return Err(format!("模型服务已停用（id={id}）"));
    }
    let credential = open_credential(path, &provider.stored_key)?;
    let allow_keyless = provider.is_local();
    if !allow_keyless && credential.trim().is_empty() {
        return Err(format!("模型服务没有配置 Key（id={id}）"));
    }
    let route = provider.route(
        config["model"].as_str().unwrap_or_default(),
        Some(&credential),
    );
    let protocol = route["apiProtocol"].as_str().unwrap_or("chat-completions");
    let base_url = if provider.base_url.trim().is_empty() {
        provider.default_endpoint(protocol)
    } else {
        provider.base_url.trim()
    };
    if base_url.is_empty() {
        return Err(format!("模型服务没有填端点（id={id}）"));
    }
    let mut config = config.clone();
    config["baseUrl"] = json!(base_url);
    config["apiProtocol"] = json!(protocol);
    config["serviceProfile"] = json!(provider.profile());
    config["protocolSource"] = route["source"].clone();
    config["capabilities"] = route["capabilities"].clone();
    Ok(ResolvedModel {
        config,
        credential: (!credential.trim().is_empty()).then_some(credential),
        allow_keyless,
    })
}

pub(crate) fn list(app_db: Option<&Path>) -> Result<Vec<Value>, String> {
    let Some(path) = app_db else {
        return Err("模型服务配置库未启用".into());
    };
    if std::fs::exists(path).is_ok_and(|exists| !exists) {
        return Ok(Vec::new());
    }
    let connection = open(path)?;
    let exists: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='providers')",
            [],
            |row| row.get(0),
        )
        .map_err(|_| "读取模型服务配置失败")?;
    if !exists {
        return Ok(Vec::new());
    }
    let mut statement = connection
        .prepare("SELECT * FROM providers ORDER BY id")
        .map_err(|_| "读取模型服务配置失败")?;
    let rows = statement
        .query_map([], read_provider)
        .map_err(|_| "读取模型服务配置失败")?;
    rows.map(|row| {
        row.map_err(|_| "读取模型服务配置失败".into())
            .map(|provider| provider.public_view(path))
    })
    .collect()
}

fn open(path: &Path) -> Result<Connection, String> {
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|_| "无法打开模型服务配置库")?;
    connection
        .busy_timeout(Duration::from_secs(5))
        .map_err(|_| "无法打开模型服务配置库")?;
    Ok(connection)
}

fn field(row: &Row<'_>, name: &str) -> rusqlite::Result<String> {
    let Ok(index) = row.as_ref().column_index(name) else {
        return Ok(String::new());
    };
    let stored = row.get_ref(index)?;
    match stored {
        ValueRef::Null => Ok(String::new()),
        ValueRef::Text(raw) | ValueRef::Blob(raw) => {
            String::from_utf8(raw.to_vec()).map_err(|err| {
                rusqlite::Error::FromSqlConversionFailure(index, stored.data_type(), Box::new(err))
            })
        }
        _ => row.get(index),
    }
}

fn read_provider(row: &Row<'_>) -> rusqlite::Result<Provider> {
    let api = field(row, "api_protocol")?;
    let read_json = |key| {
        field(row, key)
            .map(|body| serde_json::from_str::<Value>(&body).unwrap_or_else(|_| json!({})))
    };
    Ok(Provider {
        id: row.get("id")?,
        name: row.get("name")?,
        kind: row.get("type")?,
        base_url: field(row, "base_url")?,
        api_protocol: if api.is_empty() {
            "chat-completions".into()
        } else {
            api
        },
        enabled: row.get("enabled")?,
        stored_key: field(row, "api_key")?,
        manual: field(row, "routing_mode")? == "manual",
        metadata: read_json("model_metadata")?,
        overrides: read_json("model_overrides")?,
        capabilities: read_json("capability_overrides")?,
        models: serde_json::from_str(&field(row, "models")?).unwrap_or_default(),
    })
}

fn open_credential(db_path: &Path, stored: &str) -> Result<String, String> {
    let Some(encoded) = stored.strip_prefix("enc:v1:") else {
        if stored.starts_with("enc:") {
            return Err("模型凭据版本不受支持".into());
        }
        return Ok(stored.to_owned());
    };
    let unreadable = || "模型凭据解不开：请检查主密钥或保存新的凭据".to_owned();
    let env_key = std::env::var("AICLAW_MASTER_KEY")
        .ok()
        .filter(|key| !key.trim().is_empty());
    let key_storage = match env_key {
        Some(value) => value,
        None => std::fs::read_to_string(db_path.with_file_name("secret.key"))
            .map_err(|_| unreadable())?,
    };
    let key_storage = key_storage.trim().as_bytes();
    if key_storage.len() != 64 || !key_storage.iter().all(u8::is_ascii_hexdigit) {
        return Err(unreadable());
    }
    let mut key = [0u8; 32];
    for (byte, pair) in key.iter_mut().zip(key_storage.chunks_exact(2)) {
        *byte = std::str::from_utf8(pair)
            .ok()
            .and_then(|hex| u8::from_str_radix(hex, 16).ok())
            .ok_or_else(unreadable)?;
    }
    let mut ciphertext = STANDARD.decode(encoded).map_err(|_| unreadable())?;
    if ciphertext.len() < 12 + 16 {
        return Err(unreadable());
    }
    let nonce = Nonce::try_assume_unique_for_key(&ciphertext[..12]).map_err(|_| unreadable())?;
    let cipher = LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &key).map_err(|_| unreadable())?);
    let plain = cipher
        .open_in_place(nonce, Aad::empty(), &mut ciphertext[12..])
        .map_err(|_| unreadable())?;
    String::from_utf8(plain.to_vec()).map_err(|_| unreadable())
}

impl Provider {
    fn is_local(&self) -> bool {
        matches!(self.kind.as_str(), "ollama" | "lm-studio" | "local")
    }

    fn profile(&self) -> &str {
        if self.kind != "openai-compatible" {
            return &self.kind;
        }
        let Ok(url) = Url::parse(&self.base_url) else {
            return &self.kind;
        };
        match url.host_str().unwrap_or("") {
            "openrouter.ai" => "openrouter",
            "api.openai.com" => "openai",
            host if host.ends_with(".openai.azure.com") => "azure",
            "api.anthropic.com" => "claude",
            "generativelanguage.googleapis.com"
                if !url.path().trim_end_matches('/').ends_with("/openai") =>
            {
                "gemini"
            }
            _ => &self.kind,
        }
    }

    fn default_endpoint(&self, protocol: &str) -> &str {
        if self.is_local() {
            return match self.kind.as_str() {
                "ollama" => "http://127.0.0.1:11434/v1",
                "lm-studio" => "http://127.0.0.1:1234/v1",
                _ => "",
            };
        }
        match protocol {
            "anthropic-messages" => return "https://api.anthropic.com/v1",
            "gemini" => return "https://generativelanguage.googleapis.com/v1beta",
            _ => {}
        }
        match self.profile() {
            "openai" => "https://api.openai.com/v1",
            "qwen" => "https://dashscope.aliyuncs.com/compatible-mode/v1",
            "kimi" => "https://api.moonshot.cn/v1",
            "openrouter" => "https://openrouter.ai/api/v1",
            "claude" => "https://api.anthropic.com/v1",
            "gemini" => "https://generativelanguage.googleapis.com/v1beta/openai",
            _ => "",
        }
    }

    fn route(&self, model: &str, credential: Option<&str>) -> Value {
        let profile = self.profile();
        let mut source = format!("service:{profile}");
        let mut capabilities = Map::new();
        let mut evidence = Map::new();
        let mut protocol = match profile {
            "claude" => "anthropic-messages",
            "gemini" => "gemini",
            _ => "chat-completions",
        };
        let identity_matches = match self.metadata["identity"].as_str().unwrap_or("") {
            "" => true,
            identity => credential.is_some_and(|key| {
                let digest = Sha256::digest(format!("{}\0{}\0{}", self.kind, self.base_url, key));
                identity
                    == digest
                        .iter()
                        .map(|byte| format!("{byte:02x}"))
                        .collect::<String>()
            }),
        };
        let metadata_matches = identity_matches
            && self.metadata["profile"] == profile
            && self.metadata["baseUrl"] == self.base_url;
        if metadata_matches {
            merge_capabilities(
                &mut capabilities,
                &mut evidence,
                &self.metadata["supplemental"][model],
                "public-catalog",
            );
        }
        const RESPONSES: &[&str] = &[
            "gpt-6-astra",
            "gpt-6-astra-2026-09-03",
            "gpt-6.1-sol",
            "gpt-6.1-sol-2026-09-29",
            "gpt-6.1-terra",
            "gpt-6.1-terra-2026-10-26",
            "gpt-6-sol",
            "gpt-6-sol-2026-09-22",
            "gpt-6-luna",
            "gpt-6-luna-2026-09-22",
            "gpt-5.6-sol",
            "gpt-5.6-terra",
            "gpt-5.6-luna",
        ];
        if matches!(profile, "openai" | "azure") && RESPONSES.contains(&model) {
            protocol = "responses";
            source = format!("builtin:2026-11-02:{profile}");
            merge_capabilities(
                &mut capabilities,
                &mut evidence,
                &json!({"tools":"supported","reasoning":"supported"}),
                &source,
            );
        }
        if profile == "openai" && matches!(model, "gpt-6.2-sol" | "gpt-6.2-astra") {
            protocol = "responses";
            source = "builtin:2026-11-18:openai".into();
            merge_capabilities(
                &mut capabilities,
                &mut evidence,
                &json!({"tools":"supported","vision":"supported","audioInput":"unsupported","reasoning":"supported","reasoningEfforts":"low,medium,high,xhigh,max,ultra","contextWindow":922000}),
                &source,
            );
        }
        if metadata_matches {
            merge_capabilities(
                &mut capabilities,
                &mut evidence,
                &self.metadata["models"][model],
                "endpoint",
            );
        }
        if !capabilities.contains_key("vision")
            && self.models.iter().any(|entry| {
                entry.split_once('#').is_some_and(|(name, marks)| {
                    name == model && marks.split(',').any(|mark| mark == "vision")
                })
            })
        {
            merge_capabilities(
                &mut capabilities,
                &mut evidence,
                &json!({"vision":"supported"}),
                "model-mark",
            );
        }
        merge_capabilities(
            &mut capabilities,
            &mut evidence,
            &self.capabilities[model],
            "user",
        );
        if capabilities
            .get("reasoning")
            .is_some_and(|value| value == "unsupported")
        {
            capabilities.remove("reasoningEfforts");
            evidence.remove("reasoningEfforts");
        }
        if let Some(api) = capabilities.get("apiProtocol").and_then(Value::as_str) {
            protocol = api;
            source = evidence["apiProtocol"]["source"]
                .as_str()
                .unwrap_or_default()
                .into();
        }
        if self.manual {
            protocol = &self.api_protocol;
            source = "service-override".into();
        }
        if let Some(api) = self.overrides[model]
            .as_str()
            .filter(|value| !value.is_empty())
        {
            protocol = api;
            source = "model-override".into();
        }
        let protocol = protocol.to_owned();
        if capabilities.contains_key("apiProtocol") {
            capabilities.insert("apiProtocol".into(), json!(protocol));
        }
        evidence.insert("apiProtocol".into(), json!({"source":source}));
        json!({"apiProtocol":protocol,"source":source,"capabilities":capabilities,"evidence":evidence})
    }

    fn public_view(&self, path: &Path) -> Value {
        let credential = open_credential(path, &self.stored_key).ok();
        let mut routes = Map::new();
        for entry in &self.models {
            let model = entry.split('#').next().unwrap_or(entry);
            routes.insert(model.into(), self.route(model, credential.as_deref()));
        }
        let default = self.route("", credential.as_deref());
        json!({
            "id":self.id,"name":self.name,"type":self.kind,"apiProtocol":self.api_protocol,
            "baseUrl":self.base_url,"defaultBaseUrl":self.default_endpoint(default["apiProtocol"].as_str().unwrap_or("")),
            "apiKeySet":credential.is_some_and(|key| !key.trim().is_empty()),"apiKeyOptional":self.is_local(),
            "enabled":self.enabled,"models":self.models,"serviceProfile":self.profile(),
            "routingMode":if self.manual {"manual"} else {"auto"},
            "modelOverrides":self.overrides,"capabilityOverrides":self.capabilities,"modelRoutes":routes
        })
    }
}

fn merge_capabilities(
    capabilities: &mut Map<String, Value>,
    evidence: &mut Map<String, Value>,
    input: &Value,
    source: &str,
) {
    for key in [
        "apiProtocol",
        "contextWindow",
        "audioInput",
        "tools",
        "vision",
        "reasoning",
        "reasoningEfforts",
    ] {
        let value = &input[key];
        let valid = match key {
            "apiProtocol" => matches!(
                value.as_str(),
                Some("chat-completions" | "responses" | "anthropic-messages" | "gemini")
            ),
            "contextWindow" => value
                .as_u64()
                .is_some_and(|limit| limit > 0 && limit <= 100_000_000),
            "reasoningEfforts" => value.as_str().is_some_and(|value| !value.is_empty()),
            _ => matches!(value.as_str(), Some("supported" | "unsupported")),
        };
        if valid {
            capabilities.insert(key.into(), value.clone());
            evidence.insert(key.into(), json!({"source":source}));
        }
    }
}
