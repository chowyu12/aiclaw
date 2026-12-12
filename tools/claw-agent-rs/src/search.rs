use std::{path::Path, time::Duration};

use chrono::Utc;
use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, TransactionBehavior, params};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::credentials::{contains_encrypted_credentials, open_credential, seal_credential};

mod client;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS search_engine_configs (
  id INTEGER PRIMARY KEY AUTOINCREMENT, provider TEXT NOT NULL, name TEXT NOT NULL,
  base_url TEXT NOT NULL, api_key TEXT, enabled INTEGER NOT NULL DEFAULT 0,
  created_at DATETIME, updated_at DATETIME
);";

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Changes {
    id: i64,
    provider: Option<String>,
    name: Option<String>,
    base_url: Option<String>,
    api_key: Option<String>,
    enabled: Option<bool>,
}

#[derive(Clone, PartialEq, Eq)]
struct Engine {
    id: i64,
    provider: String,
    name: String,
    base_url: String,
    stored_key: String,
    enabled: bool,
}

impl Engine {
    fn key(&self, path: &Path) -> Result<String, String> {
        open_credential(path, &self.stored_key)
            .map(|value| value.trim().to_owned())
            .map_err(|_| "无法解密搜索引擎 Key，请恢复主密钥或重新保存 Key".into())
    }

    fn view(&self, path: &Path) -> Value {
        json!({
            "id":self.id,
            "provider":self.provider,
            "name":self.name,
            "baseUrl":self.base_url,
            "apiKeySet":self.key(path).is_ok_and(|key| !key.is_empty()),
            "enabled":self.enabled,
        })
    }
}

fn row(row: &Row<'_>) -> rusqlite::Result<Engine> {
    Ok(Engine {
        id: row.get("id")?,
        provider: row.get("provider")?,
        name: row.get("name")?,
        base_url: row.get("base_url")?,
        stored_key: row.get::<_, Option<String>>("api_key")?.unwrap_or_default(),
        enabled: row.get("enabled")?,
    })
}

fn read_error(_: rusqlite::Error) -> String {
    "读取搜索引擎配置失败".into()
}

fn write_error(_: rusqlite::Error) -> String {
    "保存搜索引擎配置失败".into()
}

fn store(path: &Path, flags: OpenFlags) -> rusqlite::Result<Connection> {
    let connection = Connection::open_with_flags(path, flags)?;
    connection.busy_timeout(Duration::from_secs(5))?;
    Ok(connection)
}

fn read_store(path: &Path) -> Result<Option<Connection>, String> {
    if std::fs::exists(path).is_ok_and(|exists| !exists) {
        return Ok(None);
    }
    let connection = store(path, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(read_error)?;
    let exists: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='search_engine_configs')",
        [],
        |row| row.get(0),
    ).map_err(read_error)?;
    Ok(exists.then_some(connection))
}

fn read_engine(connection: &Connection, id: i64) -> Result<Engine, String> {
    connection
        .query_row("SELECT * FROM search_engine_configs WHERE id=?", [id], row)
        .optional()
        .map_err(read_error)?
        .ok_or_else(|| "搜索引擎不存在".into())
}

pub(crate) fn list(path: &Path) -> Result<Value, String> {
    let Some(connection) = read_store(path)? else {
        return Ok(json!({"engines":[]}));
    };
    let mut query = connection
        .prepare("SELECT * FROM search_engine_configs ORDER BY id")
        .map_err(read_error)?;
    let rows = query.query_map([], row).map_err(read_error)?;
    let engines = rows
        .map(|row| row.map_err(read_error).map(|item| item.view(path)))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(json!({"engines":engines}))
}

pub(crate) fn save(path: &Path, value: Value, updating: bool) -> Result<Value, String> {
    save_checked(path, value, updating, None, false)
}

fn save_checked(
    path: &Path,
    value: Value,
    updating: bool,
    expected: Option<&Engine>,
    make_default: bool,
) -> Result<Value, String> {
    let input: Changes = serde_json::from_value(value).map_err(|_| "搜索引擎配置无效")?;
    let mut flags = OpenFlags::SQLITE_OPEN_READ_WRITE;
    if updating {
        if input.id <= 0 {
            return Err("搜索引擎 ID 无效".into());
        }
    } else {
        if let Some(parent) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(|_| "无法创建搜索引擎配置目录")?;
        }
        flags |= OpenFlags::SQLITE_OPEN_CREATE;
    }
    let mut connection = store(path, flags).map_err(write_error)?;
    let tx = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(write_error)?;
    tx.execute_batch(SCHEMA).map_err(write_error)?;
    let old = if updating {
        Some(read_engine(&tx, input.id)?)
    } else {
        None
    };
    if expected.is_some() && old.as_ref() != expected {
        return Err("搜索引擎配置已改变，请重新打开配置卡片".into());
    }
    let provider = input
        .provider
        .as_deref()
        .map(str::trim)
        .or_else(|| old.as_ref().map(|item| item.provider.as_str()))
        .unwrap_or_default();
    let kind = client::Provider::parse(provider)?;
    let name = input
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .or_else(|| old.as_ref().map(|item| item.name.as_str()))
        .unwrap_or(kind.label());
    let base_url = input
        .base_url
        .as_deref()
        .map(str::trim)
        .or_else(|| old.as_ref().map(|item| item.base_url.as_str()))
        .unwrap_or_default();
    if !updating || input.provider.is_some() || input.base_url.is_some() {
        kind.endpoint(base_url)?;
    }
    let stored_key = match input.api_key.as_deref().map(str::trim) {
        Some("") => String::new(),
        Some(key) if key.len() <= 16_384 => {
            let can_create = !contains_encrypted_credentials(&tx)?
                && !path.with_file_name("mcp-oauth.enc").exists();
            seal_credential(path, key, can_create)?
        }
        Some(_) => return Err("搜索引擎 Key 过长".into()),
        None => old
            .as_ref()
            .map(|item| item.stored_key.clone())
            .unwrap_or_default(),
    };
    let enabled = input
        .enabled
        .unwrap_or_else(|| old.as_ref().is_some_and(|item| item.enabled));
    let now = Utc::now().naive_utc().to_string();
    let id = if updating {
        tx.execute(
            "UPDATE search_engine_configs SET provider=?,name=?,base_url=?,api_key=?,enabled=?,updated_at=? WHERE id=?",
            params![provider,name,base_url,stored_key,enabled,now,input.id],
        ).map_err(write_error)?;
        input.id
    } else {
        tx.execute(
            "INSERT INTO search_engine_configs (provider,name,base_url,api_key,enabled,created_at,updated_at) VALUES (?,?,?,?,?,?,?)",
            params![provider,name,base_url,stored_key,enabled,now,now],
        ).map_err(write_error)?;
        tx.last_insert_rowid()
    };
    if make_default {
        tx.execute(
            "UPDATE search_engine_configs SET enabled=0,updated_at=? WHERE id<>? AND enabled<>0",
            params![now, id],
        ).map_err(write_error)?;
    }
    tx.commit().map_err(write_error)?;
    Ok(Engine {
        id,
        provider: provider.into(),
        name: name.into(),
        base_url: base_url.into(),
        stored_key,
        enabled,
    }
    .view(path))
}

pub(crate) struct CardDraft {
    candidate: Engine,
    previous: Option<Engine>,
    patch: Value,
    key: String,
}

impl CardDraft {
    pub(crate) fn prepare(path: &Path, target: Option<i64>, patch: Value) -> Result<Self, String> {
        let previous = target.map(|id| {
            let db = read_store(path)?.ok_or("搜索引擎不存在")?;
            read_engine(&db, id)
        }).transpose()?;
        let mut candidate = previous.clone().unwrap_or_else(|| Engine {
            id: 0, provider: "tavily".into(), name: String::new(), base_url: String::new(),
            stored_key: String::new(), enabled: false,
        });
        if let Some(provider) = patch["provider"].as_str() {
            candidate.provider = provider.trim().into();
        }
        if let Some(endpoint) = patch["baseUrl"].as_str() {
            candidate.base_url = endpoint.trim().into();
        }
        let provider = client::Provider::parse(&candidate.provider)?;
        let endpoint = provider.endpoint(&candidate.base_url)?;
        let key = match patch["apiKey"].as_str().map(str::trim).filter(|key| !key.is_empty()) {
            Some(key) if key.len() <= 16_384 => key.to_owned(),
            Some(_) => return Err("搜索引擎 Key 过长".into()),
            None => {
                if let Some(old) = previous.as_ref().filter(|old| !old.stored_key.is_empty()) {
                    let old_endpoint = client::Provider::parse(&old.provider)?.endpoint(&old.base_url)?;
                    if old.provider != candidate.provider || old_endpoint.origin() != endpoint.origin() {
                        return Err("更改搜索服务商或地址来源后，请重新输入 API Key".into());
                    }
                }
                candidate.key(path)?
            }
        };
        Ok(Self { candidate, previous, patch, key })
    }

    pub(crate) fn has_key(&self) -> bool {
        !self.key.is_empty()
    }

    pub(crate) async fn probe(&self) -> bool {
        client::search(&self.candidate, &self.key, "AIClaw", 3).await.is_ok()
    }

    pub(crate) fn save(mut self, path: &Path, connected: bool, enable: bool, default: bool) -> Result<(), String> {
        self.patch["id"] = json!(self.candidate.id);
        self.patch["enabled"] = json!(connected && (self.candidate.enabled || enable || default));
        save_checked(path, self.patch, self.previous.is_some(), self.previous.as_ref(), default && connected)?;
        Ok(())
    }
}

pub(crate) fn delete(path: &Path, id: i64) -> Result<Value, String> {
    if id <= 0 {
        return Err("搜索引擎 ID 无效".into());
    }
    let connection = store(path, OpenFlags::SQLITE_OPEN_READ_WRITE).map_err(write_error)?;
    let affected = connection
        .execute("DELETE FROM search_engine_configs WHERE id=?", [id])
        .map_err(write_error)?;
    if affected == 0 {
        return Err("搜索引擎不存在".into());
    }
    Ok(json!({}))
}

fn active(path: &Path) -> Result<Option<(Engine, String)>, String> {
    let Some(connection) = read_store(path)? else {
        return Ok(None);
    };
    let mut statement = connection.prepare(
        "SELECT * FROM search_engine_configs WHERE enabled<>0 AND length(trim(api_key))>0 ORDER BY id",
    ).map_err(read_error)?;
    let rows = statement.query_map([], row).map_err(read_error)?;
    for row in rows {
        let engine = row.map_err(read_error)?;
        if let Ok(key) = engine.key(path)
            && !key.is_empty()
            && client::Provider::parse(&engine.provider).is_ok()
        {
            return Ok(Some((engine, key)));
        }
    }
    Ok(None)
}

pub(crate) fn is_enabled(path: &Path) -> bool {
    active(path).is_ok_and(|engine| engine.is_some())
}

#[derive(Deserialize)]
struct Query {
    query: String,
    limit: Option<i64>,
}

pub(crate) async fn execute(path: &Path, input: &str) -> Result<String, String> {
    let input: Query = serde_json::from_str(input).map_err(|_| "无效的联网搜索参数")?;
    let path = path.to_owned();
    let (engine, key) = tokio::task::spawn_blocking(move || active(&path))
        .await
        .map_err(|_| "无法读取搜索引擎配置")??
        .ok_or("请在设置中启用已配置 Key 的搜索引擎")?;
    let response = client::search(&engine, &key, &input.query, input.limit.unwrap_or(5)).await?;
    Ok(response.to_string())
}

#[derive(Deserialize)]
struct Probe {
    id: i64,
    query: String,
}

pub(crate) async fn test(path: &Path, input: Value) -> Result<Value, String> {
    let input: Probe = serde_json::from_value(input).map_err(|_| "无效的搜索测试参数")?;
    if input.id <= 0 {
        return Err("搜索引擎 ID 无效".into());
    }
    let path = path.to_owned();
    let (engine, key) = tokio::task::spawn_blocking(move || {
        let connection = read_store(&path)?.ok_or("搜索引擎不存在")?;
        let engine = read_engine(&connection, input.id)?;
        let key = engine.key(&path)?;
        Ok::<_, String>((engine, key))
    })
    .await
    .map_err(|_| "无法读取搜索引擎配置")??;
    let mut result = client::search(&engine, &key, &input.query, 3).await?;
    result.as_object_mut().unwrap().remove("query");
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configuration_cards_do_not_send_saved_keys_to_a_different_origin() {
        let directory = tempfile::tempdir().unwrap();
        let db = directory.path().join("app.db");
        let engine = save(&db, json!({
            "provider":"tavily","name":"Example","baseUrl":"https://first.example","apiKey":"fixture-key"
        }), false).unwrap();
        let id = engine["id"].as_i64();
        assert!(CardDraft::prepare(&db, id, json!({"baseUrl":"https://second.example"})).is_err());
        let same = CardDraft::prepare(&db, id, json!({"baseUrl":"https://first.example/search"})).unwrap();
        assert!(same.has_key());
        let other = CardDraft::prepare(&db, id, json!({
            "baseUrl":"https://second.example","apiKey":"replacement-key"
        })).unwrap();
        assert_eq!(other.key, "replacement-key");
        assert!(!list(&db).unwrap().to_string().contains("fixture-key"));
    }

    #[test]
    fn selecting_a_default_is_atomic_and_rejects_a_stale_test() {
        let directory = tempfile::tempdir().unwrap();
        let db = directory.path().join("app.db");
        let first = save(&db, json!({"name":"First","provider":"tavily","enabled":true}), false).unwrap();
        let second = save(&db, json!({"name":"Second","provider":"tavily","enabled":false}), false).unwrap();
        let target = second["id"].as_i64();
        let stale = CardDraft::prepare(&db, target, json!({"name":"Rename stale"})).unwrap();
        save(&db, json!({"id":target,"name":"Concurrent edit"}), true).unwrap();
        assert!(stale.save(&db, true, false, true).is_err());
        assert_eq!(list(&db).unwrap()["engines"][0]["enabled"], true);
        let valid = CardDraft::prepare(&db, target, json!({})).unwrap();
        valid.save(&db, true, false, true).unwrap();
        let state = list(&db).unwrap();
        assert_eq!(state["engines"][0]["id"], first["id"]);
        assert_eq!(state["engines"][0]["enabled"], false);
        assert_eq!(state["engines"][1]["enabled"], true);
    }
}
