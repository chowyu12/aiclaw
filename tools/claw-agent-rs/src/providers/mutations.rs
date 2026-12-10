use std::{collections::HashMap, path::Path, time::Duration};

use chrono::Utc;
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use url::Url;

use super::read_provider;
use crate::credentials::seal_credential;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS providers (
  id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL, type TEXT NOT NULL,
  base_url TEXT NOT NULL, api_key TEXT, models TEXT, enabled INTEGER NOT NULL DEFAULT 1,
  revision INTEGER NOT NULL DEFAULT 1, routing_mode TEXT NOT NULL DEFAULT 'auto',
  api_protocol TEXT NOT NULL DEFAULT 'chat-completions', model_overrides TEXT,
  capability_overrides TEXT, model_metadata TEXT, created_at DATETIME, updated_at DATETIME
);";
const ADD_COLUMNS: &[(&str, &str)] = &[
    ("revision", "INTEGER NOT NULL DEFAULT 1"),
    ("routing_mode", "TEXT NOT NULL DEFAULT 'auto'"),
    ("api_protocol", "TEXT NOT NULL DEFAULT 'chat-completions'"),
    ("model_overrides", "TEXT"),
    ("capability_overrides", "TEXT"),
    ("model_metadata", "TEXT"),
    ("created_at", "DATETIME"),
    ("updated_at", "DATETIME"),
];

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Changes {
    id: i64,
    name: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    base_url: Option<String>,
    api_key: Option<String>,
    enabled: Option<bool>,
    api_protocol: Option<String>,
    routing_mode: Option<String>,
    models: Option<Vec<String>>,
    model_overrides: Option<Map<String, Value>>,
    capability_overrides: Option<Map<String, Value>>,
}

pub(crate) fn create(app_db: Option<&Path>, params: Value) -> Result<Value, String> {
    save(app_db, params, false)
}

pub(crate) fn update(app_db: Option<&Path>, params: Value) -> Result<Value, String> {
    save(app_db, params, true)
}

fn save(app_db: Option<&Path>, input: Value, updating: bool) -> Result<Value, String> {
    let path = app_db.ok_or("模型服务配置库未启用")?;
    let input: Changes = serde_json::from_value(input).map_err(|_| "无效的模型服务配置")?;
    if updating && input.id <= 0 {
        return Err("无效的模型服务 ID".into());
    }
    let mut connection = open_write(path, !updating)?;
    let tx = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql_error)?;
    tx.execute_batch(SCHEMA).map_err(sql_error)?;
    let old = if updating {
        Some(
            tx.query_row(
                "SELECT * FROM providers WHERE id=?",
                [input.id],
                read_provider,
            )
            .optional()
            .map_err(sql_error)?
            .ok_or("模型服务不存在")?,
        )
    } else {
        None
    };
    let name = input
        .name
        .as_deref()
        .map(str::trim)
        .or(old.as_ref().map(|item| item.name.as_str()))
        .filter(|name| !name.is_empty())
        .ok_or("名字不能为空")?;
    let kind = input
        .kind
        .as_deref()
        .map(str::trim)
        .or(old.as_ref().map(|item| item.kind.as_str()))
        .unwrap_or("openai-compatible");
    let kind = if kind.is_empty() {
        "openai-compatible"
    } else {
        kind
    };
    let base = input
        .base_url
        .as_deref()
        .map(|base| base.trim().trim_end_matches('/'))
        .or(old.as_ref().map(|item| item.base_url.as_str()))
        .unwrap_or("");
    if !base.is_empty() && (!updating || input.kind.is_some() || input.base_url.is_some()) {
        validate_endpoint(base, local(kind))?;
    }
    if let Some(current) = &old
        && (current.is_local() || local(kind))
        && (current.kind != kind || current.base_url != base)
        && !current.stored_key.is_empty()
        && input.api_key.is_none()
    {
        return Err("更换本地模型服务或地址前，请清除旧 Key 或一并填写新 Key".into());
    }
    let mode = input
        .routing_mode
        .as_deref()
        .filter(|mode| updating || !mode.is_empty())
        .unwrap_or_else(|| {
            if input
                .api_protocol
                .as_deref()
                .is_some_and(|api| updating || !api.is_empty())
                || old.as_ref().is_some_and(|item| item.manual)
            {
                "manual"
            } else {
                "auto"
            }
        });
    if !matches!(mode, "auto" | "manual") {
        return Err("无效的模型路由模式".into());
    }
    let api = input
        .api_protocol
        .as_deref()
        .or(old.as_ref().map(|item| item.api_protocol.as_str()))
        .unwrap_or("");
    let api = if api.is_empty() {
        "chat-completions"
    } else {
        api
    };
    if !valid_protocol(api) {
        return Err("不支持的模型 API 协议".into());
    }
    if let Some(overrides) = &input.model_overrides {
        for (model, value) in overrides {
            valid_name(model)?;
            if !value.as_str().is_some_and(valid_protocol) {
                return Err("无效的模型协议覆盖".into());
            }
        }
    }
    if let Some(overrides) = &input.capability_overrides {
        for (model, value) in overrides {
            valid_name(model)?;
            validate_capabilities(value)?;
        }
    }
    let enabled = input
        .enabled
        .unwrap_or_else(|| old.as_ref().is_none_or(|item| item.enabled));
    let models = input.models.map(merge_models).unwrap_or_else(|| {
        old.as_ref()
            .map(|item| item.models.clone())
            .unwrap_or_default()
    });
    let overrides = input.model_overrides.map(Value::Object).unwrap_or_else(|| {
        old.as_ref()
            .map(|item| item.overrides.clone())
            .unwrap_or_else(|| json!({}))
    });
    let capabilities = input
        .capability_overrides
        .map(Value::Object)
        .unwrap_or_else(|| {
            old.as_ref()
                .map(|item| item.capabilities.clone())
                .unwrap_or_else(|| json!({}))
        });
    let stored_key = match input.api_key.as_deref().map(str::trim) {
        Some("") => String::new(),
        Some(key) => seal_credential(path, key, !contains_encrypted_credentials(&tx)?)?,
        None => old
            .as_ref()
            .map(|item| item.stored_key.clone())
            .unwrap_or_default(),
    };

    ensure_columns(&tx)?;
    let now = Utc::now().to_rfc3339();
    let id = if updating {
        tx.execute(
            "UPDATE providers SET name=?1, type=?2, base_url=?3, api_key=?4, models=?5, enabled=?6,
                api_protocol=?7, routing_mode=?8, model_overrides=?9, capability_overrides=?10,
                updated_at=?11, revision=COALESCE(revision,1)+1 WHERE id=?12",
            params![
                name,
                kind,
                base,
                stored_key,
                json!(models).to_string(),
                enabled,
                api,
                mode,
                overrides.to_string(),
                capabilities.to_string(),
                now,
                input.id
            ],
        )
        .map_err(sql_error)?;
        input.id
    } else {
        tx.execute(
            "INSERT INTO providers (name,type,base_url,api_key,models,enabled,api_protocol,routing_mode,
                model_overrides,capability_overrides,created_at,updated_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?11)",
            params![name,kind,base,stored_key,json!(models).to_string(),enabled,api,mode,
                overrides.to_string(),capabilities.to_string(),now],
        ).map_err(sql_error)?;
        tx.last_insert_rowid()
    };
    let saved = tx
        .query_row("SELECT * FROM providers WHERE id=?", [id], read_provider)
        .map_err(sql_error)?;
    tx.commit().map_err(sql_error)?;
    Ok(saved.public_view(path))
}

pub(crate) fn delete(app_db: Option<&Path>, params: &Value) -> Result<(), String> {
    let path = app_db.ok_or("模型服务配置库未启用")?;
    let id = params["id"]
        .as_i64()
        .filter(|id| *id > 0)
        .ok_or("无效的模型服务 ID")?;
    if std::fs::exists(path).is_ok_and(|exists| !exists) {
        return Ok(());
    }
    let connection = open_write(path, false)?;
    let exists: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='providers')",
            [],
            |row| row.get(0),
        )
        .map_err(sql_error)?;
    if exists {
        connection
            .execute("DELETE FROM providers WHERE id=?", [id])
            .map_err(sql_error)?;
    }
    Ok(())
}

pub(super) fn ensure_columns(connection: &Connection) -> Result<(), String> {
    let mut migrate_legacy_routing = false;
    for &(column, definition) in ADD_COLUMNS {
        let exists: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('providers') WHERE name=?)",
                [column],
                |row| row.get(0),
            )
            .map_err(sql_error)?;
        if !exists {
            migrate_legacy_routing |= column == "routing_mode";
            connection
                .execute(
                    &format!("ALTER TABLE providers ADD COLUMN {column} {definition}"),
                    [],
                )
                .map_err(sql_error)?;
        }
    }
    if migrate_legacy_routing {
        connection
            .execute(
                "UPDATE providers SET routing_mode='manual'
             WHERE api_protocol <> 'chat-completions' OR type IN ('claude','gemini')",
                [],
            )
            .map_err(sql_error)?;
    }
    Ok(())
}

pub(super) fn open_write(path: &Path, create: bool) -> Result<Connection, String> {
    let mut flags = OpenFlags::SQLITE_OPEN_READ_WRITE;
    if create {
        flags |= OpenFlags::SQLITE_OPEN_CREATE;
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent).map_err(|_| "无法创建模型服务配置目录")?;
        }
    }
    let connection = Connection::open_with_flags(path, flags).map_err(sql_error)?;
    connection
        .busy_timeout(Duration::from_secs(5))
        .map_err(sql_error)?;
    Ok(connection)
}

fn sql_error(_: rusqlite::Error) -> String {
    "写入模型服务配置库失败".into()
}

fn contains_encrypted_credentials(connection: &Connection) -> Result<bool, String> {
    for (table, column) in [
        ("providers", "api_key"),
        ("search_engine_configs", "api_key"),
        ("plugin_configs", "value"),
    ] {
        let exists: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name=?2)",
                params![table, column],
                |row| row.get(0),
            )
            .map_err(sql_error)?;
        if exists
            && connection
                .query_row(
                    &format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE CAST({column} AS TEXT) LIKE 'enc:%')"),
                    [],
                    |row| row.get::<_, bool>(0),
                )
                .map_err(sql_error)?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn local(kind: &str) -> bool {
    matches!(kind, "ollama" | "lm-studio" | "local")
}

pub(super) fn validate_endpoint(base: &str, local: bool) -> Result<(), String> {
    let url = Url::parse(base).map_err(|_| "无效的模型服务地址")?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.has_host()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || base.split_once("://").is_some_and(|(_, rest)| {
            rest.split('/')
                .next()
                .is_some_and(|host| host.contains('@'))
        })
    {
        return Err("模型服务地址必须使用 HTTP(S)，且不含凭据、查询或片段".into());
    }
    let local_host = url.host().is_some_and(|host| match host {
        url::Host::Domain(domain) => domain.eq_ignore_ascii_case("localhost"),
        url::Host::Ipv4(address) => address.is_private() || address.is_loopback(),
        url::Host::Ipv6(address) => address.to_ipv4_mapped().map_or(
            address.is_unique_local() || address.is_loopback(),
            |address| address.is_private() || address.is_loopback(),
        ),
    });
    if local && url.scheme() == "http" && !local_host {
        return Err("本地模型服务需要 HTTPS 地址，或使用 localhost、私有 IP 的 HTTP 地址".into());
    }
    Ok(())
}

fn valid_protocol(value: &str) -> bool {
    matches!(
        value,
        "chat-completions" | "responses" | "anthropic-messages" | "gemini"
    )
}

fn valid_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.trim() != name {
        return Err("无效的模型覆盖名称".into());
    }
    Ok(())
}

fn validate_capabilities(value: &Value) -> Result<(), String> {
    let values = value.as_object().ok_or("无效的模型能力覆盖")?;
    for (key, value) in values {
        let valid = match key.as_str() {
            "apiProtocol" => value
                .as_str()
                .is_some_and(|value| value.is_empty() || valid_protocol(value)),
            "contextWindow" => value.as_u64().is_some_and(|window| window <= 100_000_000),
            "reasoningEfforts" => value.as_str().is_some_and(|value| {
                value.split(',').all(|effort| {
                    matches!(
                        effort.trim(),
                        "" | "none"
                            | "minimal"
                            | "low"
                            | "medium"
                            | "high"
                            | "xhigh"
                            | "max"
                            | "ultra"
                    )
                })
            }),
            "tools" | "audioInput" | "vision" | "reasoning" => {
                matches!(value.as_str(), Some("" | "supported" | "unsupported"))
            }
            _ => false,
        };
        if !valid {
            return Err("无效的模型能力覆盖".into());
        }
    }
    Ok(())
}

const ROLES: [&str; 4] = ["vision", "stt", "tts", "image"];

pub(super) fn split_model(mark: &str) -> (&str, u64, [bool; 4]) {
    let (spec, context) = mark.split_once('@').map_or((mark, 0), |(spec, context)| {
        (spec, context.trim().parse::<u64>().unwrap_or(0))
    });
    let (name, roles) = spec.split_once('#').unwrap_or((spec, ""));
    let roles = ROLES.map(|role| {
        roles
            .split(',')
            .any(|item| item.trim().eq_ignore_ascii_case(role))
    });
    (name.trim(), context, roles)
}

fn merge_models(entries: Vec<String>) -> Vec<String> {
    let mut indexes = HashMap::new();
    let mut models: Vec<(String, u64, [bool; 4])> = Vec::new();
    for entry in entries {
        let (name, context, roles) = split_model(&entry);
        if name.is_empty() {
            continue;
        }
        let index = *indexes.entry(name.to_lowercase()).or_insert_with(|| {
            models.push((name.to_owned(), 0, [false; 4]));
            models.len() - 1
        });
        let (_, limit, prior_roles) = &mut models[index];
        *limit = (*limit).max(context);
        for (mark, next) in prior_roles.iter_mut().zip(roles) {
            *mark |= next;
        }
    }
    models
        .into_iter()
        .map(|(mut name, context, roles)| {
            let roles = ROLES
                .into_iter()
                .zip(roles)
                .filter_map(|(role, enabled)| enabled.then_some(role))
                .collect::<Vec<_>>();
            if !roles.is_empty() {
                name.push('#');
                name.push_str(&roles.join(","));
            }
            if context > 0 {
                name.push('@');
                name.push_str(&context.to_string());
            }
            name
        })
        .collect()
}
