use std::{path::Path, time::Duration};

use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, types::ValueRef};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use url::Url;

mod catalog;
pub(crate) mod mutations;
pub(crate) mod chatgpt;
pub(crate) mod vertex;
mod public_catalog;
pub(crate) use catalog::{diagnose, discover, fetch};
pub(crate) use mutations::{create, delete, update};
pub(crate) use public_catalog::auto_mark;

use crate::credentials::open_credential;

#[derive(PartialEq)]
struct Provider {
    id: i64,
    revision: i64,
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

#[derive(Clone)]
pub(crate) struct RoleModel {
    pub(crate) model: String,
    provider_id: i64,
}

impl RoleModel {
    pub(crate) fn configured(role: &Value) -> Option<Self> {
        let provider_id = role["providerId"].as_i64().filter(|id| *id > 0)?;
        let model = role["model"].as_str()?.trim();
        if model.is_empty() || model.len() > 512 {
            return None;
        }
        Some(Self {
            model: model.into(),
            provider_id,
        })
    }

    // Check availability without loading credentials for every tool catalog.
    pub(crate) fn enabled(&self, database: &Path) -> bool {
        open(database).ok().and_then(|db| db.query_row(
            "SELECT enabled FROM providers WHERE id=? AND type NOT IN ('chatgpt-plan','github-copilot')",
            [self.provider_id], |row| row.get::<_, bool>(0),
        ).ok()).unwrap_or(false)
    }

    pub(crate) fn resolve(&self, database: &Path) -> Result<ResolvedModel, String> {
        let resolved = resolve(
            Some(database),
            &json!({"providerId":self.provider_id,"model":self.model}),
        )?;
        if matches!(resolved.config["serviceProfile"].as_str(), Some("chatgpt-plan" | "github-copilot")) {
            return Err("订阅渠道仅支持对话模型".into());
        }
        Ok(resolved)
    }
}

pub(crate) struct ResolvedModel {
    pub config: Value,
    pub credential: Option<String>,
    pub allow_keyless: bool,
}

#[cfg(feature = "copilot")]
pub(crate) fn copilot_account(path: &Path, id: i64) -> Result<Value, String> {
    let connection = open(path)?;
    let provider = connection
        .query_row("SELECT * FROM providers WHERE id = ?", [id], read_provider)
        .optional()
        .map_err(|_| "读取模型服务配置失败")?
        .filter(|provider| provider.kind == "github-copilot")
        .ok_or("GitHub Copilot 渠道不存在")?;
    serde_json::from_str(&open_credential(path, &provider.stored_key)?)
        .map_err(|_| "GitHub Copilot 渠道尚未授权".into())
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
    if provider.kind == "chatgpt-plan" {
        let identity = open_credential(path, &provider.stored_key)?;
        if !serde_json::from_str::<chatgpt::Account>(&identity).is_ok_and(|a| a.connected()) {
            return Err("请在模型服务中连接 ChatGPT 账号".into());
        }
        let mut config = config.clone();
        config["baseUrl"] = json!(chatgpt::RESOURCE);
        config["apiProtocol"] = json!("responses");
        config["serviceProfile"] = json!("chatgpt-plan");
        let route = provider.route(config["model"].as_str().unwrap_or_default(), Some(&identity));
        config["capabilities"] = route["capabilities"].clone();
        return Ok(ResolvedModel {
            config,
            credential: Some(json!({"database":path,"providerId":provider.id}).to_string()),
            allow_keyless: false,
        });
    }
    if provider.kind == "github-copilot" {
        let stored = open_credential(path, &provider.stored_key)?;
        let account: Value = serde_json::from_str(&stored).map_err(|_| "请连接 GitHub Copilot 账号")?;
        let mut config = config.clone();
        config["baseUrl"] = json!("https://api.githubcopilot.com");
        config["apiProtocol"] = json!("chat-completions");
        config["serviceProfile"] = json!("github-copilot");
        config["copilotAccount"] = account;
        return Ok(ResolvedModel {config, credential: None, allow_keyless: false});
    }
    let credential = open_credential(path, &provider.stored_key)?;
    let allow_keyless = provider.is_local();
    if !allow_keyless && !vertex::uses_adc(&provider.kind) && credential.trim().is_empty() {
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
    mutations::validate_bailian(&provider.kind, base_url, Some(&credential))?;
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

pub(crate) fn collaborator_models(app_db: Option<&Path>) -> Result<Vec<Value>, String> {
    if app_db.is_none() {
        return Ok(Vec::new());
    }
    let mut choices = Vec::new();
    for provider in list(app_db)? {
        if provider["enabled"] != true
            || (provider["apiKeySet"] != true && provider["apiKeyOptional"] != true)
            || ["baseUrl", "defaultBaseUrl"].iter().all(|field| {
                provider[field]
                    .as_str()
                    .is_none_or(|url| url.trim().is_empty())
            })
        {
            continue;
        }
        for entry in provider["models"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            let (model, context, roles) = mutations::split_model(entry);
            let capabilities = &provider["modelRoutes"][model]["capabilities"];
            if model.trim().is_empty()
                || capabilities["tools"] == "unsupported"
                || !roles[0] && roles[1..].contains(&true) && capabilities["tools"] != "supported"
            {
                continue;
            }
            choices.push(json!({"providerId":provider["id"],"model":model,"contextWindow":context,
                "reasoningEfforts":capabilities["reasoningEfforts"],"vision":capabilities["vision"]}));
        }
    }
    Ok(choices)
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
    let kind: String = row.get("type")?;
    let manual = if row.as_ref().column_index("routing_mode").is_ok() {
        field(row, "routing_mode")? == "manual"
    } else {
        (!api.is_empty() && api != "chat-completions")
            || matches!(kind.as_str(), "claude" | "gemini")
    };
    let read_json = |key| {
        field(row, key)
            .map(|body| serde_json::from_str::<Value>(&body).unwrap_or_else(|_| json!({})))
    };
    Ok(Provider {
        id: row.get("id")?,
        revision: row
            .as_ref()
            .column_index("revision")
            .ok()
            .and_then(|index| row.get::<_, Option<i64>>(index).ok().flatten())
            .unwrap_or(1),
        name: row.get("name")?,
        kind,
        base_url: field(row, "base_url")?,
        api_protocol: if api.is_empty() {
            "chat-completions".into()
        } else {
            api
        },
        enabled: row.get("enabled")?,
        stored_key: field(row, "api_key")?,
        manual,
        metadata: read_json("model_metadata")?,
        overrides: read_json("model_overrides")?,
        capabilities: read_json("capability_overrides")?,
        models: serde_json::from_str(&field(row, "models")?).unwrap_or_default(),
    })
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
            "chatgpt-plan" => chatgpt::RESOURCE,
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
            "claude" | "vertex-claude" => "anthropic-messages",
            "chatgpt-plan" => "responses",
            "gemini" => "gemini",
            _ => "chat-completions",
        };
        let identity_matches = match self.metadata["identity"].as_str().unwrap_or("") {
            "" => true,
            identity => credential.is_some_and(|key| identity == self.catalog_identity(key)),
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
        if matches!(profile, "openai" | "chatgpt-plan") && model == "gpt-6.3-astra" {
            protocol = "responses";
            source = format!("builtin:2026-12-15:{profile}");
            // The compaction budget uses max input, excluding the 128k output reserve.
            let mut defaults = json!({
                "tools":"supported", "vision":"supported", "reasoning":"supported",
                "reasoningEfforts":"low,medium,high,xhigh,max", "contextWindow":922000
            });
            if profile == "openai" {
                defaults["audioInput"] = json!("supported");
            }
            merge_capabilities(&mut capabilities, &mut evidence, &defaults, &source);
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
                let (name, _, roles) = mutations::split_model(entry);
                name == model && roles[0]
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

    fn catalog_identity(&self, key: &str) -> String {
        // OAuth token rotation does not change the account's model catalog.
        let account = (self.kind == "chatgpt-plan")
            .then(|| serde_json::from_str::<chatgpt::Account>(key).ok())
            .flatten();
        let key = account.as_ref().map_or(key, |a| a.subject.as_str());
        Sha256::digest(format!("{}\0{}\0{}", self.kind, self.base_url, key))
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    fn catalog_metadata(&self, key: &str) -> Value {
        let identity = self.catalog_identity(key);
        let reusable = self.metadata["profile"] == self.profile()
            && self.metadata["baseUrl"] == self.base_url
            && self.metadata["identity"]
                .as_str()
                .is_none_or(|value| value.is_empty() || value == identity);
        let mut metadata = if reusable {
            self.metadata.clone()
        } else {
            json!({})
        };
        metadata["identity"] = json!(identity);
        metadata["profile"] = json!(self.profile());
        metadata["baseUrl"] = json!(self.base_url);
        metadata
    }

    fn public_view(&self, path: &Path) -> Value {
        let credential = open_credential(path, &self.stored_key).ok();
        let mut routes = Map::new();
        // A missing subscription catalog must not prevent offline startup.
        // Keep the fallback out of storage so it cannot pollute later syncs.
        let fallback;
        let models = if self.kind == "chatgpt-plan" && self.models.is_empty() {
            fallback = vec!["gpt-6.3-astra".to_owned(), "gpt-6-luna".to_owned()];
            &fallback
        } else {
            &self.models
        };
        for entry in models {
            let (model, _, _) = mutations::split_model(entry);
            routes.insert(model.into(), self.route(model, credential.as_deref()));
        }
        let default = self.route("", credential.as_deref());
        let key_set = if self.kind == "chatgpt-plan" {
            chatgpt::decode_account(path, &self.stored_key).is_ok_and(|account| account.connected())
        } else {
            credential.is_some_and(|key| !key.trim().is_empty())
        };
        json!({
            "id":self.id,"name":self.name,"type":self.kind,"apiProtocol":self.api_protocol,
            "baseUrl":self.base_url,"defaultBaseUrl":self.default_endpoint(default["apiProtocol"].as_str().unwrap_or("")),
            "apiKeySet":key_set,"apiKeyOptional":self.is_local(),"googleCloudAuth":vertex::uses_adc(&self.kind),
            "enabled":self.enabled,"models":models,"serviceProfile":self.profile(),
            "subscriptionFetchedAt":self.metadata["subscriptionFetchedAt"].as_i64(),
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

#[cfg(test)]
mod astra_tests {
    use super::*;

    #[test]
    fn astra_routes_match_the_catalog_and_enforce_fixed_efforts() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("app.db");
        let model = "gpt-6.3-astra";
        let api = create(
            Some(&path),
            json!({
                "name":"OpenAI","type":"openai","baseUrl":"https://api.openai.com/v1",
                "apiKey":"fixture","models":[model,"gpt-6.2-astra"],"enabled":true
            }),
        )
        .unwrap();
        let account = json!({"client_id":"fixture","subject":"test","label":"account",
            "id_token":"id","access_token":"access","refresh_token":"refresh","expires_at":0});
        let plan = mutations::save_account_provider(
            &path,
            json!({
                "name":"ChatGPT","type":"chatgpt-plan","baseUrl":chatgpt::RESOURCE,
                "apiProtocol":"responses","apiKey":account.to_string(),"models":[model]
            }),
            false,
        )
        .unwrap();
        for provider in [&api, &plan] {
            let config = resolve(
                Some(&path),
                &json!({"providerId":provider["id"],"model":model}),
            )
            .unwrap()
            .config;
            assert_eq!(config["apiProtocol"], "responses");
            let caps = &config["capabilities"];
            assert_eq!(caps, &provider["modelRoutes"][model]["capabilities"]);
            assert_eq!(caps["contextWindow"], 922000);
            for key in ["vision", "tools", "reasoning"] {
                assert_eq!(caps[key], "supported");
            }
            assert_eq!(caps["reasoningEfforts"], "low,medium,high,xhigh,max");
            assert_eq!(
                crate::reasoning::wire_effort(&config, "max", true)
                    .unwrap()
                    .as_deref(),
                Some("max")
            );
            assert!(crate::reasoning::wire_effort(&config, "ultra", true).is_err());
        }
        assert_eq!(
            api["modelRoutes"][model]["capabilities"]["audioInput"],
            "supported"
        );
        assert_eq!(
            api["modelRoutes"]["gpt-6.2-astra"]["capabilities"]["audioInput"],
            "unsupported"
        );
    }
}
