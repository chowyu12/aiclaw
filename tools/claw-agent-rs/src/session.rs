use std::{path::Path, time::Duration};

use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::session_store::{has_column, open_existing_for_write};

const SESSION_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS sessions (
    id TEXT PRIMARY KEY, title TEXT NOT NULL DEFAULT '',
    created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL,
    workdir TEXT NOT NULL DEFAULT '', model TEXT NOT NULL DEFAULT '',
    turn_count INTEGER NOT NULL DEFAULT 0, config TEXT NOT NULL DEFAULT '{}',
    messages TEXT NOT NULL DEFAULT '[]',
    archived_at INTEGER NOT NULL DEFAULT 0, manual_title TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS sessions_updated_at ON sessions (updated_at DESC);
";

#[derive(Debug)]
pub(crate) enum SessionError {
    Invalid(&'static str),
    Internal(String),
}

impl From<rusqlite::Error> for SessionError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Internal(error.to_string())
    }
}

impl From<serde_json::Error> for SessionError {
    fn from(error: serde_json::Error) -> Self {
        Self::Internal(error.to_string())
    }
}

impl From<std::io::Error> for SessionError {
    fn from(error: std::io::Error) -> Self {
        Self::Internal(error.to_string())
    }
}

type SessionResult<T> = Result<T, SessionError>;

pub(crate) fn start(data_home: &Path, input: Value) -> SessionResult<Value> {
    // Store only the configuration fields understood by the public API. In
    // particular, model credentials are resolved separately by the runtime.
    let Some(mut config) = input.as_object().cloned() else {
        return Err(SessionError::Invalid("invalid params"));
    };
    config.retain(|key, _| START_FIELDS.contains(&key.as_str()));
    let model = parse_model(config.remove("model").unwrap_or(Value::Null), true)?;
    config.insert("model".into(), model);
    validate_optional_string(&config, "workdir")?;
    validate_optional_string(&config, "title")?;
    apply_approval_default(&mut config)?;

    let workdir = string(&config, "workdir");
    if !workdir.trim().is_empty() {
        std::fs::create_dir_all(workdir.trim())?;
    }
    std::fs::create_dir_all(data_home)?;
    let connection = Connection::open(data_home.join("sessions.db"))?;
    connection.busy_timeout(Duration::from_secs(5))?;
    connection.execute_batch("PRAGMA journal_mode=WAL;")?;
    connection.execute_batch(SESSION_SCHEMA)?;

    // Unlike a timestamp, this does not collide when multiple hosts share a DB.
    let id = format!("s_{}", Uuid::new_v4().simple());
    let now = Utc::now().timestamp_millis();
    let model = config["model"]["model"].as_str().unwrap_or("");
    connection.execute(
        "INSERT INTO sessions (id, title, created_at, updated_at, workdir, model, config)
         VALUES (?1, ?2, ?3, ?3, ?4, ?5, ?6)",
        params![
            id,
            string(&config, "title").trim(),
            now,
            workdir,
            model,
            Value::Object(config.clone()).to_string()
        ],
    )?;
    Ok(session_result(&id, &config))
}

pub(crate) fn resume(data_home: &Path, input: Value) -> SessionResult<Value> {
    let session_id = input["sessionId"]
        .as_str()
        .filter(|id| !id.is_empty())
        .ok_or(SessionError::Invalid("invalid params"))?;
    let refresh = match &input["refresh"] {
        Value::Null => None,
        Value::Object(refresh) => Some(refresh),
        _ => return Err(SessionError::Invalid("invalid params")),
    };
    let unavailable = SessionError::Invalid("session is archived, missing or closing");
    let Some(mut connection) = open_existing_for_write(data_home)? else {
        return Err(unavailable);
    };
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let query = if has_column(&transaction, "archived_at")? {
        "SELECT config, workdir FROM sessions WHERE id = ? AND archived_at = 0"
    } else {
        "SELECT config, workdir FROM sessions WHERE id = ?"
    };
    let Some((config, workdir)) = transaction
        .query_row(query, [session_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .optional()?
    else {
        return Err(unavailable);
    };
    let mut config: Map<String, Value> = serde_json::from_str(&config)?;
    if let Some(refresh) = refresh {
        apply_refresh(&mut config, refresh)?;
    }
    // Both columns existed before the structured session config. Preserve the
    // original workspace and keep all historical message rows untouched.
    config.entry("workdir").or_insert(json!(workdir));
    let model = parse_model(config.remove("model").unwrap_or(Value::Null), false)?;
    config.insert("model".into(), model);
    apply_approval_default(&mut config)?;
    if refresh.is_some() {
        transaction.execute(
            "UPDATE sessions SET config = ?1, model = ?2 WHERE id = ?3",
            params![
                Value::Object(config.clone()).to_string(),
                config["model"]["model"].as_str(),
                session_id
            ],
        )?;
    }
    transaction.commit()?;
    Ok(session_result(session_id, &config))
}

fn apply_refresh(
    config: &mut Map<String, Value>,
    refresh: &Map<String, Value>,
) -> SessionResult<()> {
    if let Some(model) = refresh
        .get("recoveryModel")
        .filter(|value| !value.is_null())
    {
        let model = parse_model(model.clone(), true)?;
        if model["providerId"].as_i64().unwrap_or_default() <= 0 {
            return Err(SessionError::Invalid(
                "恢复会话时请选择有效的模型服务和模型",
            ));
        }
        config.insert("model".into(), model);
    }
    for key in REFRESH_FIELDS {
        match refresh.get(*key) {
            Some(value) if !value.is_null() => {
                config.insert((*key).into(), value.clone());
            }
            _ => {
                config.remove(*key);
            }
        }
    }
    if let Some(builtins) = refresh
        .get("enabledBuiltins")
        .filter(|value| !value.is_null())
    {
        config.insert("enabledBuiltins".into(), builtins.clone());
    }
    validate_optional_string(refresh, "approvalPolicy")?;
    if let Some(policy) = refresh
        .get("approvalPolicy")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    {
        config.insert("approvalPolicy".into(), json!(policy));
    }
    Ok(())
}

fn apply_approval_default(config: &mut Map<String, Value>) -> SessionResult<()> {
    validate_optional_string(config, "approvalPolicy")?;
    match string(config, "approvalPolicy") {
        "" => {
            config.insert("approvalPolicy".into(), json!("on-write"));
        }
        "auto" | "on-write" | "always" | "never" | "bypass" => {}
        _ => return Err(SessionError::Invalid("invalid approval policy")),
    }
    Ok(())
}

fn parse_model(model: Value, public_input: bool) -> SessionResult<Value> {
    let Some(mut model) = model.as_object().cloned() else {
        return Err(SessionError::Invalid("invalid model configuration"));
    };
    if public_input {
        model.retain(|key, _| MODEL_FIELDS.contains(&key.as_str()));
    }
    for key in ["model", "baseUrl", "apiProtocol", "reasoningEffort"] {
        validate_optional_string(&model, key)?;
    }
    if string(&model, "model").trim().is_empty() {
        return Err(SessionError::Invalid("模型未配置"));
    }
    match model.get("providerId").filter(|value| !value.is_null()) {
        Some(value) if !value.is_i64() || value.as_i64().unwrap_or_default() < 0 => {
            return Err(SessionError::Invalid("invalid provider id"));
        }
        _ => {}
    }
    Ok(Value::Object(model))
}

fn validate_optional_string(config: &Map<String, Value>, field: &str) -> SessionResult<()> {
    if config
        .get(field)
        .is_some_and(|value| !value.is_null() && !value.is_string())
    {
        return Err(SessionError::Invalid("invalid params"));
    }
    Ok(())
}

fn string<'a>(config: &'a Map<String, Value>, field: &str) -> &'a str {
    config
        .get(field)
        .and_then(Value::as_str)
        .unwrap_or_default()
}

fn session_result(id: &str, config: &Map<String, Value>) -> Value {
    let model = &config["model"];
    let mut result = json!({
        "sessionId": id,
        "model": model["model"],
        "reasoningEffort": model["reasoningEffort"].as_str().unwrap_or(""),
        "tools": [],
    });
    if let Some(provider) = model["providerId"].as_i64().filter(|id| *id > 0) {
        result["providerId"] = json!(provider);
    }
    let workspace = string(config, "workdir");
    if !workspace.is_empty() {
        result["workspace"] = json!(workspace);
    }
    result
}

const START_FIELDS: &[&str] = &[
    "forkSourceId",
    "forkItemId",
    "model",
    "reasoningSummary",
    "workdir",
    "protectedPaths",
    "instructions",
    "approvalPolicy",
    "enabledBuiltins",
    "title",
    "parentId",
    "agentPath",
    "mcpServers",
    "skillDirs",
    "memoryFile",
    "enableComputerUse",
    "enableBrowser",
    "enableEmail",
    "mailboxAddress",
    "enableSchedule",
    "enableAppConfig",
    "enableAttachments",
    "locale",
    "disableSandbox",
    "codeMode",
    "roles",
    "modelSeesImages",
];

const REFRESH_FIELDS: &[&str] = &[
    "mcpServers",
    "skillDirs",
    "memoryFile",
    "enableComputerUse",
    "enableBrowser",
    "enableEmail",
    "mailboxAddress",
    "enableSchedule",
    "enableAppConfig",
    "enableAttachments",
    "locale",
    "disableSandbox",
    "codeMode",
    "roles",
    "modelSeesImages",
];

const MODEL_FIELDS: &[&str] = &[
    "protocolSource",
    "serviceProfile",
    "capabilities",
    "providerId",
    "apiProtocol",
    "baseUrl",
    "model",
    "reasoningEffort",
    "reasoningExplicit",
    "temperature",
    "maxTokens",
    "contextWindow",
    "configuredContextWindow",
];
