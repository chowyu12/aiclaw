use std::{path::Path, time::Duration};

use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::session_store::{has_column, open_existing_for_write};

mod fork;
pub(crate) use fork::{fork, prefix as fork_prefix};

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
    InvalidDetail(String),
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
    start_with_prefix(data_home, input, "s_")
}

pub(crate) fn start_channel(data_home: &Path, input: Value) -> SessionResult<Value> {
    start_with_prefix(data_home, input, "c_")
}

fn start_with_prefix(data_home: &Path, input: Value, prefix: &str) -> SessionResult<Value> {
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
    let id = format!("{prefix}{}", Uuid::new_v4().simple());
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
    let (mut config, workdir) = read_active_config(&transaction, session_id)?;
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

pub(crate) fn configure(
    data_home: &Path,
    app_db: Option<&Path>,
    input: Value,
) -> SessionResult<Value> {
    let params = input
        .as_object()
        .ok_or(SessionError::Invalid("invalid params"))?;
    for field in [
        "sessionId",
        "workspace",
        "reasoningEffort",
        "approvalPolicy",
    ] {
        validate_optional_string(params, field)?;
    }
    let session_id = string(params, "sessionId");
    if session_id.is_empty() {
        return Err(SessionError::Invalid("invalid params"));
    }
    let workspace = params.get("workspace").and_then(Value::as_str);
    let effort = params.get("reasoningEffort").and_then(Value::as_str);
    let approval_policy = string(params, "approvalPolicy");
    let model_input = match params.get("model") {
        None | Some(Value::Null) => None,
        Some(Value::Object(model)) if string(model, "model").trim().is_empty() => {
            validate_optional_string(model, "model")?;
            None
        }
        Some(model) => Some(parse_model(model.clone(), true)?),
    };
    let exclusive = effort.is_some() || !approval_policy.is_empty();
    if exclusive
        && (session_id.starts_with("c_")
            || workspace.is_some()
            || model_input.is_some()
            || effort.is_some() && !approval_policy.is_empty())
    {
        return Err(SessionError::Invalid(
            "推理强度和审批策略需要单独更新桌面会话",
        ));
    }
    if let Some(workspace) = workspace.map(str::trim).filter(|value| !value.is_empty()) {
        let directory = std::fs::metadata(workspace).is_ok_and(|value| value.is_dir());
        if !directory {
            return Err(SessionError::Invalid("工作区不可用，或不是目录"));
        }
    }

    let Some(mut connection) = open_existing_for_write(data_home)? else {
        return Err(SessionError::Invalid(
            "session is archived, missing or closing",
        ));
    };
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let (mut config, saved_workdir) = read_active_config(&tx, session_id)?;
    let old_model = config.get("model").cloned().unwrap_or(Value::Null);
    let mut next_model = model_input.clone().unwrap_or_else(|| old_model.clone());
    if model_input.is_some() {
        if next_model["providerId"].as_i64().unwrap_or_default() == 0
            && next_model["baseUrl"]
                .as_str()
                .unwrap_or("")
                .trim()
                .is_empty()
        {
            for field in ["providerId", "baseUrl", "apiProtocol"] {
                if next_model[field].is_null() || next_model[field] == "" || next_model[field] == 0
                {
                    next_model[field] = old_model[field].clone();
                }
            }
        }
        if next_model["reasoningEffort"] == old_model["reasoningEffort"]
            && old_model["reasoningExplicit"] == true
        {
            next_model["reasoningExplicit"] = json!(true);
        }
    }
    if model_input.is_some() || effort.is_some() {
        let mut resolved =
            crate::providers::resolve(app_db, &next_model).map_err(SessionError::InvalidDetail)?;
        if let Some(effort) = effort {
            next_model["reasoningEffort"] = json!(effort);
            next_model["reasoningExplicit"] = json!(true);
            resolved.config["reasoningEffort"] = json!(effort);
            resolved.config["reasoningExplicit"] = json!(true);
        }
        crate::chat_model::ChatModel::prepare(
            &resolved.config,
            Vec::new(),
            resolved.credential,
            resolved.allow_keyless,
            Vec::new(),
        )
        .map_err(SessionError::InvalidDetail)?;
    }
    if !approval_policy.is_empty() {
        if !matches!(approval_policy, "auto" | "on-write" | "always" | "bypass") {
            return Err(SessionError::Invalid("invalid desktop approval policy"));
        }
        config.insert("approvalPolicy".into(), json!(approval_policy));
    }
    let next_workdir = workspace.map(str::trim).unwrap_or(&saved_workdir);
    let public_model = parse_model(next_model.clone(), true)?;
    config.insert("workdir".into(), json!(next_workdir));
    config.insert("model".into(), next_model.clone());
    if model_input.is_some() {
        // Context accounting belongs to the model that produced it.
        config.remove("contextUsage");
        if ["providerId", "model", "baseUrl", "apiProtocol"]
            .into_iter()
            .any(|key| old_model[key] != next_model[key])
        {
            config.remove("modelSeesImages");
        }
    }
    tx.execute(
        "UPDATE sessions SET config=?1, model=?2, workdir=?3,
         updated_at=CASE WHEN ?4 THEN ?5 ELSE updated_at END WHERE id=?6",
        params![
            Value::Object(config).to_string(),
            next_model["model"].as_str().unwrap_or(""),
            next_workdir,
            workspace.is_some() || model_input.is_some(),
            Utc::now().timestamp_millis(),
            session_id
        ],
    )?;
    tx.commit()?;
    Ok(json!({"model":public_model}))
}

fn read_active_config(
    connection: &Connection,
    session_id: &str,
) -> SessionResult<(Map<String, Value>, String)> {
    let query = if has_column(connection, "archived_at")? {
        "SELECT config, workdir FROM sessions WHERE id = ? AND archived_at = 0"
    } else {
        "SELECT config, workdir FROM sessions WHERE id = ?"
    };
    let Some((config, workdir)) = connection
        .query_row(query, [session_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .optional()?
    else {
        return Err(SessionError::Invalid(
            "session is archived, missing or closing",
        ));
    };
    Ok((serde_json::from_str(&config)?, workdir))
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
    // The desktop recovery picker sends only a replacement model. A full
    // refresh still replaces the connection and tool settings as before.
    if refresh.len() == 1 && refresh.contains_key("recoveryModel") {
        return Ok(());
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
        "tools": if config.get("codeMode") == Some(&json!(true)) { vec!["exec", "wait", "tool_search", "tool_describe", "read_tool_output", "context_archive"] } else { vec![] },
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
