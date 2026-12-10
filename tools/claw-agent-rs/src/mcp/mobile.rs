use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::Duration,
};

use chrono::Utc;
use reqwest::header::{HeaderName, HeaderValue};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::credentials::{contains_encrypted_credentials, open_credential, seal_credential};

use super::{Config, Server, Transport, read_only};

mod catalog;

const STORE_ERROR: &str = "Could not read or save the MCP connection";
const REMOVED: &str = "MCP connection was removed";
const PROBE_ERROR: &str =
    "MCP connection failed. Check the Streamable HTTP address and the service credentials.";
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS plugin_configs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    plugin_uuid TEXT NOT NULL, connection_id TEXT NOT NULL DEFAULT '',
    key TEXT NOT NULL, value TEXT, secret NUMERIC NOT NULL, updated_at DATETIME
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_plugin_config_conn_key
    ON plugin_configs(plugin_uuid, connection_id, key);";

#[derive(Clone)]
pub(super) struct Mobile {
    db: PathBuf,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Input {
    #[serde(flatten)]
    connection: Saved,
    keep_saved: bool,
}

#[derive(Clone, Default, Deserialize, PartialEq, Serialize)]
#[serde(default)]
struct Saved {
    id: String,
    url: String,
    headers: HashMap<String, String>,
    enabled: bool,
}

impl Mobile {
    pub(super) fn new(db: PathBuf) -> Self {
        Self { db }
    }

    pub(super) fn rows(
        &self,
        config: &Value,
    ) -> (Vec<Value>, std::collections::BTreeMap<String, String>) {
        let mut rows = Vec::new();
        let mut errors = std::collections::BTreeMap::new();
        if let Some(references) = config.as_object() {
            for (name, reference) in references.iter().take(super::MAX_SERVERS) {
                match self.row(name, reference) {
                    Ok(row) => rows.push(row),
                    Err(error) => {
                        errors.insert(name.clone(), error);
                    }
                }
            }
        }
        (rows, errors)
    }

    fn row(&self, name: &str, reference: &Value) -> Result<Value, String> {
        let config = if let Some(id) = reference["mobileConnection"].as_str() {
            let saved = load(&self.db, id)?;
            if !saved.enabled {
                return Err("MCP connection is disabled or unavailable".into());
            }
            saved
        } else {
            serde_json::from_value(reference.clone())
                .map_err(|_| "Invalid MCP connection parameters")?
        };
        let config = config.validate()?;
        Ok(
            json!({"id":name,"label":name,"enabled":true,"transport":"http",
            "url":config.url,"headers":config.headers,"mobileConnection":reference["mobileConnection"]}),
        )
    }
}

impl Config {
    pub(crate) fn mobile(path: PathBuf, db: PathBuf) -> Self {
        Self {
            mobile: Some(Mobile::new(db.clone())),
            ..Self::new(path, db.with_file_name("mcp-oauth.enc"))
        }
    }

    pub(crate) fn is_mobile(&self) -> bool {
        self.mobile.is_some()
    }

    pub(crate) async fn mobile_request(
        &self,
        method: &str,
        params: Value,
    ) -> Result<Value, String> {
        let mobile = self.mobile.as_ref().ok_or("MCP market is unavailable")?;
        if method == "mobile/mcp/catalog" {
            return catalog::query(params).await;
        }
        let mut input: Input =
            serde_json::from_value(params).map_err(|_| "Invalid MCP connection parameters")?;
        if !valid_id(&input.connection.id) {
            return Err("Invalid MCP connection parameters".into());
        }
        let db = &mobile.db;
        match method {
            "mobile/mcp/delete" | "mobile/mcp/toggle" => {
                let _writer = self.writer.lock().map_err(|_| STORE_ERROR)?;
                let mut connection = writable(db)?;
                let tx = connection
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|_| STORE_ERROR)?;
                if method == "mobile/mcp/delete" {
                    tx.execute("DELETE FROM plugin_configs WHERE plugin_uuid='mobile-mcp' AND connection_id=?1 AND key='connection'",
                        [&input.connection.id]).map_err(|_| STORE_ERROR)?;
                } else {
                    let mut saved = read_saved(db, &tx, &input.connection.id)?;
                    saved.enabled = input.connection.enabled;
                    write_saved(db, &tx, &saved)?;
                }
                tx.commit().map_err(|_| STORE_ERROR)?;
                self.pool
                    .lock()
                    .unwrap()
                    .retire_mobile(&input.connection.id);
                return Ok(json!({}));
            }
            "mobile/mcp/test" | "mobile/mcp/save" => {}
            _ => return Err("Unknown MCP connection operation".into()),
        }
        let previous = if input.keep_saved {
            let saved = load(db, &input.connection.id)?;
            if !input.connection.url.trim().is_empty() && input.connection.url.trim() != saved.url {
                return Err("Re-enter credentials when changing the endpoint".into());
            }
            input.connection = saved.clone();
            Some(saved)
        } else {
            None
        };
        let mut saved = input.connection.validate()?;
        let tools = self.probe_mobile_server(&saved).await?;
        if method == "mobile/mcp/save" {
            if tools.is_empty() {
                return Err("MCP server did not provide any tools".into());
            }
            saved.enabled = true;
            let _writer = self.writer.lock().map_err(|_| STORE_ERROR)?;
            let mut connection = writable(db)?;
            let tx = connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|_| STORE_ERROR)?;
            if let Some(previous) = previous {
                if read_saved(db, &tx, &saved.id)? != previous {
                    return Err("MCP connection changed during the test. Try again.".into());
                }
            }
            write_saved(db, &tx, &saved)?;
            tx.commit().map_err(|_| STORE_ERROR)?;
            self.pool.lock().unwrap().retire_mobile(&saved.id);
        }
        Ok(json!({"tools":tools,"revision":Utc::now().timestamp_micros()}))
    }

    pub(crate) async fn mobile_probe(&self, params: Value) -> Value {
        let start = std::time::Instant::now();
        let result = async {
            let config: Saved =
                serde_json::from_value(params).map_err(|_| "Invalid MCP connection parameters")?;
            self.probe_mobile_server(&config.validate()?).await
        }
        .await;
        let duration = start.elapsed().as_millis();
        match result {
            Ok(tools) => json!({"ok":true,"tools":tools,"durationMs":duration}),
            Err(error) => json!({"ok":false,"error":error,"durationMs":duration}),
        }
    }

    async fn probe_mobile_server(&self, config: &Saved) -> Result<Vec<Value>, String> {
        let server = Server {
            id: config.id.clone(),
            label: String::new(),
            transport: Transport::Http,
            enabled: true,
            url: config.url.clone(),
            headers: config.headers.clone(),
            command: String::new(),
            args: Vec::new(),
            env: HashMap::new(),
            oauth: false,
            mobile_connection: None,
        };
        let connection = server.open(&self.oauth).await.map_err(|_| PROBE_ERROR)?;
        let (_, tools) = connection.catalog();
        let redactor = &connection.redactor;
        Ok(tools
            .iter()
            .filter(|tool| redactor.text(&tool.name) == tool.name)
            .map(|tool| {
                json!({"name":tool.name,"description":tool.description.as_deref()
                .map(|description| redactor.text(description)),"readOnly":read_only(tool)})
            })
            .collect())
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 80
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

impl Saved {
    fn validate(mut self) -> Result<Self, String> {
        let address = self.url.trim();
        let invalid_url =
            "Enter a complete HTTPS MCP endpoint without URL login credentials or placeholders";
        let url = url::Url::parse(address).map_err(|_| invalid_url)?;
        if address.len() > 4096
            || url.scheme() != "https"
            || url.host().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
            || address.contains(['{', '}', '<', '>'])
        {
            return Err(invalid_url.into());
        }
        if self.headers.len() > 12 {
            return Err("Too many HTTP headers".into());
        }
        let mut headers = HashMap::new();
        for (name, value) in self.headers {
            let name = HeaderName::from_bytes(name.trim().as_bytes())
                .map_err(|_| "Invalid or duplicate HTTP header")?;
            let name = name.as_str();
            let value = value.trim();
            if value.is_empty()
                || value.len() > 8192
                || HeaderValue::from_str(value).is_err()
                || name.starts_with("mcp-")
                || name.starts_with("proxy-")
            {
                return Err("Invalid or duplicate HTTP header".into());
            }
            if matches!(
                name,
                "host"
                    | "accept"
                    | "content-type"
                    | "content-length"
                    | "transfer-encoding"
                    | "connection"
                    | "upgrade"
                    | "te"
                    | "trailer"
                    | "last-event-id"
            ) {
                return Err(format!("{name} is managed by the MCP client"));
            }
            if headers.insert(name.to_owned(), value.to_owned()).is_some() {
                return Err("Invalid or duplicate HTTP header".into());
            }
        }
        self.url = url.into();
        self.headers = headers;
        Ok(self)
    }
}

fn load(db: &Path, id: &str) -> Result<Saved, String> {
    if !valid_id(id) {
        return Err("Invalid MCP connection parameters".into());
    }
    if !db.exists() {
        return Err(REMOVED.into());
    }
    let connection = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|_| STORE_ERROR)?;
    connection
        .busy_timeout(Duration::from_secs(5))
        .map_err(|_| STORE_ERROR)?;
    let exists = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='plugin_configs')",
        [], |row| row.get::<_, bool>(0),
    ).map_err(|_| STORE_ERROR)?;
    if !exists {
        return Err(REMOVED.into());
    }
    read_saved(db, &connection, id)
}

fn read_saved(db: &Path, connection: &Connection, id: &str) -> Result<Saved, String> {
    let raw: String = connection.query_row(
        "SELECT value FROM plugin_configs WHERE plugin_uuid='mobile-mcp' AND connection_id=?1 AND key='connection'",
        [id], |row| row.get(0),
    ).optional().map_err(|_| STORE_ERROR)?.ok_or(REMOVED)?;
    let decrypted = open_credential(db, &raw).map_err(|_| STORE_ERROR)?;
    let saved: Saved = serde_json::from_str(&decrypted).map_err(|_| STORE_ERROR)?;
    if saved.id != id {
        return Err(STORE_ERROR.into());
    }
    Ok(saved)
}

fn writable(db: &Path) -> Result<Connection, String> {
    let connection = Connection::open(db).map_err(|_| STORE_ERROR)?;
    connection
        .busy_timeout(Duration::from_secs(5))
        .map_err(|_| STORE_ERROR)?;
    connection.execute_batch(SCHEMA).map_err(|_| STORE_ERROR)?;
    Ok(connection)
}

fn write_saved(db: &Path, connection: &Connection, saved: &Saved) -> Result<(), String> {
    let raw = serde_json::to_string(saved).map_err(|_| STORE_ERROR)?;
    let create_key = !contains_encrypted_credentials(connection).map_err(|_| STORE_ERROR)?;
    let stored = seal_credential(db, &raw, create_key).map_err(|_| STORE_ERROR)?;
    connection
        .execute(
            "INSERT INTO plugin_configs(plugin_uuid,connection_id,key,value,secret,updated_at)
         VALUES('mobile-mcp',?1,'connection',?2,1,?3)
         ON CONFLICT(plugin_uuid,connection_id,key) DO UPDATE SET
         value=excluded.value,secret=excluded.secret,updated_at=excluded.updated_at",
            params![saved.id, stored, Utc::now().to_rfc3339()],
        )
        .map_err(|_| STORE_ERROR)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::runtime::Runtime;

    async fn rpc(runtime: &Runtime, method: &str, params: Value) -> Value {
        let frame = json!({"jsonrpc":"2.0","id":1,"method":method,"params":params});
        runtime
            .background_request(frame.to_string().as_bytes(), Arc::new(|_| {}))
            .unwrap_or_else(|| panic!("missing route: {method}"))
            .await
    }

    #[tokio::test]
    async fn saved_mobile_connections_use_the_legacy_store_and_never_return_credentials() {
        let home = tempfile::tempdir().unwrap();
        let db = home.path().join("aiclaw.db");
        let runtime = Runtime::new(home.path().into(), Some(db.clone())).with_mobile_mcp();
        let missing = rpc(
            &runtime,
            "mobile/mcp/test",
            json!({"id":"fixture","keepSaved":true}),
        )
        .await;
        assert_eq!(missing["error"]["message"], REMOVED);
        assert!(!db.exists());

        let conn = writable(&db).unwrap();
        // Sealed using the Go secrets.Cipher with a fixed test key.
        std::fs::write(home.path().join("secret.key"), "00".repeat(32)).unwrap();
        let legacy = concat!(
            "enc:v1:YunHhJfLJvQhLImbGbs+3iES2noRz3wyAEI1aWpxRxff9u4tvLxxvvC2dYX+Tk8YA45bDu",
            "6T8IihUVZHfHvCt+vuvYxYpbin26TdnYSaPXLy00m4vOmjPKh97Zi9MmVfZB+s1lXzZG9Mmt13",
            "cO2+Toovw0eGtPOG14PbNq+KLGPIDSLZTvNg7RNB9L5E9xMN6+6qA2BPUYvByMXbY/Uf5DeRCJ2/Jg==",
        );
        conn.execute(
            "INSERT INTO plugin_configs(plugin_uuid,connection_id,key,value,secret)
            VALUES('mobile-mcp','fixture','connection',?1,1)",
            [legacy],
        )
        .unwrap();
        assert_eq!(
            load(&db, "fixture").unwrap().headers["Authorization"],
            "Bearer fixture-secret"
        );
        let original = json!({"docs":{"mobileConnection":"fixture","mobileRevision":42}});
        let mobile = Mobile::new(db.clone());
        let (rows, errors) = mobile.rows(&original);
        assert!(errors.is_empty());
        assert_eq!(rows[0]["headers"]["authorization"], "Bearer fixture-secret");

        let invalid = rpc(
            &runtime,
            "mobile/mcp/test",
            json!({
                "id":"fixture","url":"https://other.example.org/mcp","keepSaved":true
            }),
        )
        .await;
        assert_eq!(
            invalid["error"]["message"],
            "Re-enter credentials when changing the endpoint"
        );
        let disabled = rpc(
            &runtime,
            "mobile/mcp/toggle",
            json!({"id":"fixture","enabled":false}),
        )
        .await;
        assert_eq!(disabled["result"], json!({}));
        let (rows, errors) = mobile.rows(&original);
        assert!(rows.is_empty());
        assert!(errors["docs"].contains("disabled"));
        let stored: String = conn
            .query_row("SELECT value FROM plugin_configs", [], |row| row.get(0))
            .unwrap();
        assert!(stored.starts_with("enc:v1:") && stored != legacy);
        assert_eq!(
            load(&db, "fixture").unwrap().headers["Authorization"],
            "Bearer fixture-secret"
        );

        let deleted = rpc(&runtime, "mobile/mcp/delete", json!({"id":"fixture"})).await;
        assert_eq!(deleted["result"], json!({}));
        assert!(mobile.rows(&original).0.is_empty());
        assert_eq!(
            conn.query_row("SELECT count(*) FROM plugin_configs", [], |row| row
                .get::<_, i32>(0))
                .unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn mobile_mcp_rejects_addresses_and_headers_before_opening_connections() {
        let home = tempfile::tempdir().unwrap();
        let db = home.path().join("aiclaw.db");
        let runtime = Runtime::new(home.path().into(), Some(db.clone())).with_mobile_mcp();
        for url in [
            "http://example.org/mcp",
            "https://user:password@example.org/mcp",
            "https://example.org/{token}/mcp",
            "https://example.org/mcp#fragment",
        ] {
            let frame = rpc(
                &runtime,
                "mobile/mcp/save",
                json!({"id":"fixture","url":url}),
            )
            .await;
            assert!(
                frame["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("HTTPS")
            );
        }
        for headers in [
            json!({"authorization":"one","Authorization":"two"}),
            json!({"Mcp-Session-Id":"fixture"}),
            json!({"Authorization":"one\r\ntwo"}),
            json!({"Host":"example.org"}),
        ] {
            let frame = rpc(
                &runtime,
                "mobile/mcp/save",
                json!({
                    "id":"fixture","url":"https://example.org/mcp","headers":headers
                }),
            )
            .await;
            assert!(frame["error"].is_object());
        }
        assert!(!db.exists());
    }

    #[test]
    fn disabling_a_saved_connection_keeps_other_sessions_mcp_connections() {
        use super::super::{enabled_servers, reuse::Pool};
        let rows = [
            json!({"id":"docs","label":"docs","transport":"http","enabled":true,
                "url":"https://example.org/mcp","mobileConnection":"saved-docs"}),
            json!({"id":"wiki","label":"wiki","transport":"http","enabled":true,
                "url":"https://example.org/wiki","mobileConnection":"saved-wiki"}),
        ];
        let mut pool = Pool::default();
        let first = pool.slots("one", enabled_servers(&rows).0.into_iter());
        let second = pool.slots("two", enabled_servers(&rows).0.into_iter());
        pool.retire_mobile("saved-docs");
        for slots in [&first, &second] {
            assert!(slots[0].1.is_retired());
            assert!(!slots[1].1.is_retired());
        }
    }

    #[tokio::test]
    #[ignore = "uses public MCP network services"]
    async fn public_mobile_mcp_catalogs_and_connections() {
        let home = tempfile::tempdir().unwrap();
        let db = home.path().join("aiclaw.db");
        let runtime = Runtime::new(home.path().into(), Some(db.clone())).with_mobile_mcp();
        let list = |params| rpc(&runtime, "mobile/mcp/catalog", params);
        let (official, propick, scope, detail) = tokio::join!(
            list(json!({"source":"registry"})),
            list(json!({"source":"registry","query":"ae.propick/propick"})),
            list(json!({"source":"modelscope","query":"fetch","language":"zh"})),
            list(json!({"source":"modelscope","id":"@modelcontextprotocol/fetch","language":"zh"}))
        );
        assert!(
            official["result"]["entries"]
                .as_array()
                .is_some_and(|entries| !entries.is_empty()),
            "{official}"
        );
        let next = official["result"]["next"]
            .as_str()
            .expect("Registry cursor");
        let more = list(json!({"source":"registry","cursor":next})).await;
        assert!(
            more["result"]["entries"]
                .as_array()
                .is_some_and(|entries| !entries.is_empty()),
            "{more}"
        );
        assert_ne!(
            more["result"]["entries"][0]["id"],
            official["result"]["entries"][0]["id"]
        );
        assert!(
            scope["result"]["entries"]
                .as_array()
                .is_some_and(|entries| !entries.is_empty()),
            "{scope}"
        );
        assert_eq!(
            detail["result"]["id"], "@modelcontextprotocol/fetch",
            "{detail}"
        );
        let entry = &propick["result"]["entries"][0];
        assert_eq!(entry["url"], "https://propick.ae/mcp", "{propick}");
        assert_eq!(entry["headers"][0]["name"], "Authorization");
        assert_eq!(entry["restriction"], "setup");

        let microsoft = "https://learn.microsoft.com/api/mcp";
        let deepwiki = "https://mcp.deepwiki.com/mcp";
        let (manual, wiki) = tokio::join!(
            rpc(&runtime, "mcp/probe", json!({"server":{"url":microsoft}})),
            rpc(
                &runtime,
                "mobile/mcp/test",
                json!({"id":"deepwiki","url":deepwiki})
            )
        );
        assert_eq!(manual["result"]["ok"], true, "{manual}");
        assert!(
            wiki["result"]["tools"]
                .as_array()
                .is_some_and(|tools| !tools.is_empty()),
            "{wiki}"
        );
        assert!(
            !db.exists(),
            "testing connections must not persist credentials"
        );

        let saved = rpc(
            &runtime,
            "mobile/mcp/save",
            json!({"id":"learn","url":microsoft}),
        )
        .await;
        assert!(
            saved["result"]["tools"]
                .as_array()
                .is_some_and(|tools| !tools.is_empty()),
            "{saved}"
        );
        let reopened = Config::mobile(home.path().join("mcp-servers.json"), db.clone());
        let references = json!({"learn":{"mobileConnection":"learn","mobileRevision":saved["result"]["revision"]}});
        let mounted = reopened.mount("session", &references).await;
        let search = mounted
            .tools
            .values()
            .find(|tool| tool.spec.name == "microsoft_docs_search")
            .unwrap_or_else(|| panic!("search missing: {:?}", mounted.status));
        let result = search
            .call(
                json!({"query":"Microsoft Azure CLI install"})
                    .as_object()
                    .unwrap()
                    .clone(),
            )
            .await
            .unwrap();
        assert!(result.to_ascii_lowercase().contains("azure"));
        let disabled = rpc(
            &runtime,
            "mobile/mcp/toggle",
            json!({"id":"learn","enabled":false}),
        )
        .await;
        assert_eq!(disabled["result"], json!({}));
        assert_eq!(
            reopened
                .mount("session", &references)
                .await
                .definitions()
                .count(),
            0
        );
        eprintln!(
            "Registry and ModelScope browsed; Microsoft Learn tool called; DeepWiki tools listed"
        );
    }
}
