use std::{collections::BTreeMap, path::PathBuf, sync::LazyLock};

use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    desktop_plugins::PLUGINS,
    plugin_configs::{self, Key},
};

use super::{
    settings::{Account, Mailbox},
    transport,
};

const ID: &str = "aiclaw.email";
// Same namespace and bundle identifier used by the Go installer.
const UUID: &str = "260c1267-f7d9-593c-b6bf-b29260fbb4d4";
const MANIFEST: &str = include_str!("../../../../internal/plugins/bundled/email/plugin.json");
static BUNDLE: LazyLock<Value> =
    LazyLock::new(|| serde_json::from_str(MANIFEST).expect("valid bundled email manifest"));
const ERROR: &str = "无法读取或保存桌面邮箱配置";

type Fields = BTreeMap<String, String>;

#[derive(Clone)]
pub(crate) struct Desktop(PathBuf);

struct Saved {
    uuid: String,
    enabled: bool,
    fields: Fields,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Input {
    uuid: String,
    connection_id: String,
    enabled: bool,
    changes: Fields,
}

impl Default for Saved {
    fn default() -> Self {
        Self {
            uuid: UUID.into(),
            enabled: false,
            fields: Fields::new(),
        }
    }
}

impl Saved {
    fn field(&self, key: &str) -> &str {
        self.fields
            .get(key)
            .map(String::as_str)
            .unwrap_or_default()
            .trim()
    }

    fn missing(&self) -> Vec<&str> {
        manifest_fields()
            .filter(|(key, field)| field["required"] == true && self.field(key).is_empty())
            .map(|(key, _)| key.as_str())
            .collect()
    }

    fn account(&self) -> Result<Account, String> {
        let port = |key| {
            let value = self.field(key);
            if value.is_empty() {
                Ok(0)
            } else {
                value.parse::<u16>().map_err(|_| "邮箱端口号无效")
            }
        };
        let account = Account {
            address: self.field("address").into(),
            name: self.field("name").into(),
            username: self.field("username").into(),
            password: self.field("password").into(),
            imap_host: self.field("imap_host").into(),
            imap_port: port("imap_port")?,
            smtp_host: self.field("smtp_host").into(),
            smtp_port: port("smtp_port")?,
        };
        account.clone().normalize()?;
        Ok(account)
    }

    fn view(&self) -> Value {
        json!({
            "uuid":self.uuid,"pluginId":ID,"source":"builtin","name":BUNDLE["name"],
            "description":BUNDLE["description"],"version":BUNDLE["version"],
            "enabled":self.enabled,"permissions":BUNDLE["permissions"],"skills":0,"mcp":0,
            "tools":BUNDLE["contributes"]["tools"][0]["names"].as_array().map_or(0, Vec::len),
            "channels":0,"connections":[],"missingConfig":self.missing(),
        })
    }

    fn fields_view(&self) -> Value {
        json!(manifest_fields().map(|(key, field)| {
            let value = self.field(key);
            let secret = field["secret"] == true;
            let mut item = json!({"key":key,"type":field["type"],"description":field["description"],
                "required":field["required"] == true,"secret":secret,"isSet":!value.is_empty()});
            if !secret { item["value"] = json!(value); }
            item
        }).collect::<Vec<_>>())
    }

    fn check_uuid(&self, uuid: &str) -> Result<(), String> {
        if uuid == self.uuid {
            Ok(())
        } else {
            Err("找不到桌面邮件插件".into())
        }
    }
}

fn manifest_fields() -> impl Iterator<Item = (&'static String, &'static Value)> {
    BUNDLE["config"]
        .as_object()
        .expect("email manifest has config")
        .iter()
}

impl Desktop {
    pub(crate) fn new(db: PathBuf) -> Self {
        Self(db)
    }

    fn read_from(&self, connection: &Connection) -> Result<Saved, String> {
        let exists: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='plugins')",
                [],
                |row| row.get(0),
            )
            .map_err(|_| ERROR)?;
        let mut saved = Saved::default();
        if exists {
            let row = connection
                .query_row(
                    "SELECT uuid,enabled FROM plugins WHERE source='builtin' AND
                 (uuid=?1 OR plugin_id=?2) ORDER BY CASE uuid WHEN ?1 THEN 0 ELSE 1 END,id LIMIT 1",
                    params![UUID, ID],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?)),
                )
                .optional()
                .map_err(|_| ERROR)?;
            if let Some((uuid, enabled)) = row {
                saved.uuid = uuid;
                saved.enabled = enabled;
            }
        }
        for (key, _) in manifest_fields() {
            if let Some(value) =
                plugin_configs::read(&self.0, connection, Key(&saved.uuid, "", key))
                    .map_err(|_| "无法解密邮箱配置，请检查原有主密钥")?
            {
                saved.fields.insert(key.clone(), value);
            }
        }
        Ok(saved)
    }

    fn load(&self) -> Result<Saved, String> {
        match plugin_configs::open(&self.0, false)? {
            Some(connection) => {
                // Keep the plugin state and credentials on one SQLite snapshot.
                let tx = connection.unchecked_transaction().map_err(|_| ERROR)?;
                self.read_from(&tx)
            }
            None => Ok(Saved::default()),
        }
    }

    pub(crate) fn mailbox(&self) -> Option<Mailbox> {
        let saved = self.load().ok()?;
        if !saved.enabled {
            return None;
        }
        saved
            .account()
            .ok()
            .map(|account| Mailbox::desktop(self.clone(), saved.uuid, account.address))
    }

    pub(super) fn selected_account(&self, uuid: &str, address: &str) -> Result<Account, String> {
        let saved = self.load()?;
        saved.check_uuid(uuid)?;
        if !saved.enabled {
            return Err("邮件插件已停用，请在插件页重新启用".into());
        }
        let account = saved.account()?;
        if account.address != address {
            return Err("对话使用的邮箱已变更，请重试".into());
        }
        Ok(account)
    }

    pub(crate) fn request(&self, method: &str, params: Value) -> Result<Value, String> {
        self.request_checked(method, params, None, false)
    }

    pub(crate) fn save_from_card(&self, params: Value) -> Result<Value, String> {
        self.request_checked("plugin/saveEmail", params, None, true)
    }

    fn request_checked(
        &self,
        method: &str,
        params: Value,
        verified: Option<&Fields>,
        from_card: bool,
    ) -> Result<Value, String> {
        match method {
            "plugin/list" => return Ok(json!({"plugins":[self.load()?.view()]})),
            _ => {}
        }
        let input: Input = serde_json::from_value(params).map_err(|_| "邮箱参数无效")?;
        if !input.connection_id.is_empty() {
            return Err("桌面邮箱使用插件级配置".into());
        }
        let current = self.load()?;
        current.check_uuid(&input.uuid)?;
        if method == "plugin/config" {
            return Ok(json!({"fields":current.fields_view()}));
        }
        let parent = self.0.parent().ok_or(ERROR)?;
        std::fs::create_dir_all(parent).map_err(|_| ERROR)?;
        let mut connection = plugin_configs::open(&self.0, true)?.ok_or(ERROR)?;
        connection.execute_batch(PLUGINS).map_err(|_| ERROR)?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| ERROR)?;
        let mut saved = self.read_from(&tx)?;
        saved.check_uuid(&input.uuid)?;
        if verified.is_some_and(|fields| fields != &saved.fields) {
            return Err("邮箱配置已更改，请重新测试连接".into());
        }
        match method {
            "plugin/saveEmail" => {
                let mut changes = input.changes;
                for (key, value) in &mut changes {
                    if BUNDLE["config"].get(key).is_none()
                        || value.len() > 4096
                        || value.contains(['\r', '\n', '\0'])
                    {
                        return Err("邮箱配置项或值无效".into());
                    }
                    *value = value.trim().to_owned();
                }
                if changes.get("password").is_some_and(String::is_empty) {
                    changes.remove("password");
                }
                if from_card {
                    let changed_endpoint = [
                        "address",
                        "username",
                        "imap_host",
                        "imap_port",
                        "smtp_host",
                        "smtp_port",
                    ]
                    .iter()
                    .any(|key| {
                        changes
                            .get(*key)
                            .is_some_and(|value| value != saved.field(key))
                    });
                    if changed_endpoint
                        && !saved.field("password").is_empty()
                        && !changes.contains_key("password")
                    {
                        return Err("更改邮箱账号或服务器后，请重新输入邮箱授权码".into());
                    }
                    let changed_password = changes
                        .get("password")
                        .is_some_and(|value| value != saved.field("password"));
                    if changed_endpoint || changed_password {
                        saved.enabled = false;
                    }
                }
                saved.fields.extend(changes.clone());
                saved.account()?;
                for (key, value) in &changes {
                    plugin_configs::write_field(
                        &self.0,
                        &tx,
                        Key(&saved.uuid, "", key),
                        value,
                        BUNDLE["config"][key]["secret"] == true,
                    )?;
                }
            }
            "plugin/toggle" => {
                if input.enabled {
                    saved.account()?;
                }
                saved.enabled = input.enabled;
            }
            _ => return Err("未知的邮件插件操作".into()),
        }
        let at = Utc::now().to_rfc3339();
        tx.execute(
            "INSERT INTO plugins(uuid,plugin_id,source,name,description,version,install_dir,manifest,enabled,created_at,updated_at)
             VALUES(?1,?2,'builtin',?3,?4,?5,?6,?7,?8,?9,?9)
             ON CONFLICT(uuid) DO UPDATE SET enabled=excluded.enabled,updated_at=excluded.updated_at",
            params![saved.uuid,ID,BUNDLE["name"].as_str(),BUNDLE["description"].as_str(),
                BUNDLE["version"].as_str(),parent.join("plugins/email").to_string_lossy(),MANIFEST,saved.enabled,at],
        ).map_err(|_| ERROR)?;
        tx.commit().map_err(|_| ERROR)?;
        Ok(json!({}))
    }

    pub(crate) async fn test(&self, params: Value) -> Result<Value, String> {
        let input: Input = serde_json::from_value(params).map_err(|_| "邮箱参数无效")?;
        let saved = self.load()?;
        saved.check_uuid(&input.uuid)?;
        Self::probe(&saved).await
    }

    pub(crate) async fn test_from_card(
        &self,
        uuid: &str,
        enable: bool,
        active: impl FnOnce() -> bool + Send + 'static,
    ) -> Result<bool, String> {
        let reader = self.clone();
        let uuid = uuid.to_owned();
        let saved = tokio::task::spawn_blocking(move || {
            let saved = reader.load()?;
            saved.check_uuid(&uuid)?;
            Ok::<_, String>(saved)
        })
        .await
        .map_err(|_| ERROR)??;
        let ok = Self::probe(&saved)
            .await
            .is_ok_and(|status| status["ok"] == true);
        if ok && enable {
            let writer = self.clone();
            tokio::task::spawn_blocking(move || {
                if !active() {
                    return Err("配置请求已结束或正在保存".into());
                }
                writer.request_checked(
                    "plugin/toggle",
                    json!({"uuid":saved.uuid,"enabled":true}),
                    Some(&saved.fields),
                    false,
                )
            })
            .await
            .map_err(|_| ERROR)??;
        }
        Ok(ok)
    }

    async fn probe(saved: &Saved) -> Result<Value, String> {
        let account = match saved.account() {
            Ok(account) => super::resolve_desktop_account(account).await?,
            Err(error) => return Ok(json!({"ok":false,"error":error})),
        };
        let status = transport::test(&account).await;
        let ok = status["imap"]["ok"] == true && status["smtp"]["ok"] == true;
        let mut result = json!({"ok":ok,"imapHost":account.imap_host,"imapPort":account.imap_port,
            "smtpHost":account.smtp_host,"smtpPort":account.smtp_port});
        if !ok {
            let errors = ["imap", "smtp"]
                .into_iter()
                .filter_map(|key| {
                    status[key]["error"]
                        .as_str()
                        .map(|message| format!("{}：{message}", key.to_uppercase()))
                })
                .collect::<Vec<_>>();
            result["error"] = json!(errors.join(" · "));
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::runtime::Runtime;

    #[test]
    fn a_card_cannot_enable_mail_after_the_verified_credentials_change() {
        let dir = tempfile::tempdir().unwrap();
        let desktop = Desktop::new(dir.path().join("app.db"));
        desktop
            .save_from_card(json!({"uuid":UUID,"changes":{
                "address":"reader@example.com","password":"first-test-code"
            }}))
            .unwrap();
        let verified = desktop.load().unwrap();
        desktop
            .request("plugin/toggle", json!({"uuid":UUID,"enabled":true}))
            .unwrap();
        assert!(desktop.load().unwrap().enabled);
        desktop
            .save_from_card(json!({"uuid":UUID,"changes":{"password":"second-test-code"}}))
            .unwrap();
        assert!(!desktop.load().unwrap().enabled);
        let toggle = json!({"uuid":UUID,"enabled":true});
        assert!(
            desktop
                .request_checked("plugin/toggle", toggle, Some(&verified.fields), false)
                .is_err()
        );
        assert!(!desktop.load().unwrap().enabled);
    }

    #[tokio::test]
    async fn desktop_mail_plugin_reads_go_rows_and_updates_them_atomically() {
        let home = tempfile::tempdir().unwrap();
        let db = home.path().join("aiclaw.db");
        let rust =
            Runtime::new(home.path().join("agent-home"), Some(db.clone())).with_desktop_mail();
        let rpc = |method, params| {
            let frame = json!({"jsonrpc":"2.0","id":1,"method":method,"params":params});
            rust.dispatch(frame.to_string().as_bytes())
                .response
                .unwrap()
        };
        let first = rpc("plugin/list", json!({}));
        let bundled = &first["result"]["plugins"][0];
        assert_eq!(bundled["uuid"], UUID);
        assert_eq!(bundled["missingConfig"], json!(["address", "password"]));
        assert_eq!(bundled["enabled"], false);
        assert!(!db.exists());

        // The plugin ID and encrypted password come from the legacy Go format.
        let app = plugin_configs::open(&db, true).unwrap().unwrap();
        app.execute_batch(PLUGINS).unwrap();
        app.execute(
            "INSERT INTO plugins(uuid,plugin_id,source,name,install_dir,manifest,enabled)
             VALUES(?1,?2,'builtin','邮件','bundle-email',?3,1)",
            params![UUID, ID, MANIFEST],
        )
        .unwrap();
        std::fs::write(home.path().join("secret.key"), "00".repeat(32)).unwrap();
        for (key, value, secret) in [
            ("address", "owner@example.org", false),
            ("username", "legacy-login", false),
            (
                "password",
                "enc:v1:l/pUnXZ61BNy/aULFowx7hlya3bq6ZtNQbPO1WBHFv0CXoUSHtWOQ6TGcZW5Cmo=",
                true,
            ),
        ] {
            app.execute(
                "INSERT INTO plugin_configs(plugin_uuid,connection_id,key,value,secret)
                 VALUES(?1,'',?2,?3,?4)",
                params![UUID, key, value, secret],
            )
            .unwrap();
        }
        let state = Desktop::new(db.clone());
        let mailbox = state.mailbox().unwrap();
        assert_eq!(mailbox.account().unwrap().password, "desktop-fixture-key");
        assert_eq!(
            rpc("plugin/contributions", json!({}))["result"]["email"],
            true
        );
        let config = rpc("plugin/config", json!({"uuid":UUID}));
        let fields = config["result"]["fields"].as_array().unwrap();
        let password = fields
            .iter()
            .find(|item| item["key"] == "password")
            .unwrap();
        assert_eq!(password["isSet"], true);
        assert!(password.get("value").is_none());
        assert!(!config.to_string().contains("desktop-fixture-key"));
        assert!(
            rpc("plugin/config", json!({"uuid":UUID,"connectionId":"other"}))["error"].is_object()
        );

        let invalid = rpc(
            "plugin/saveEmail",
            json!({"uuid":UUID,"changes":{
                "address":"bad@example.org","smtp_port":"not-a-port","password":"never-save"
            }}),
        );
        assert!(invalid["error"].is_object());
        assert_eq!(mailbox.account().unwrap().address, "owner@example.org");
        assert_eq!(mailbox.account().unwrap().password, "desktop-fixture-key");

        let imap = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let smtp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let imap_port = imap.local_addr().unwrap().port();
        let smtp_port = smtp.local_addr().unwrap().port();
        let stop_imap = tokio::spawn(async move {
            drop(imap.accept().await.unwrap());
        });
        let stop_smtp = tokio::spawn(async move {
            drop(smtp.accept().await.unwrap());
        });
        let updated = rpc(
            "plugin/saveEmail",
            json!({"uuid":UUID,"changes":{
                "name":"Desktop fixture","password":"","imap_host":"127.0.0.1","imap_port":imap_port.to_string(),
                "smtp_host":"127.0.0.1","smtp_port":smtp_port.to_string()
            }}),
        );
        assert!(updated["error"].is_null(), "{updated}");
        assert_eq!(mailbox.account().unwrap().password, "desktop-fixture-key");
        let request =
            json!({"jsonrpc":"2.0","id":2,"method":"plugin/emailTest","params":{"uuid":UUID}});
        let tested = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            rust.desktop_mail_probe(request.to_string().as_bytes())
                .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(tested["result"]["ok"], false);
        assert_eq!(tested["result"]["imapPort"], imap_port);
        assert_eq!(tested["result"]["smtpPort"], smtp_port);
        assert!(
            tested["result"]["error"]
                .as_str()
                .is_some_and(|error| error.contains("IMAP") && error.contains("SMTP"))
        );
        stop_imap.await.unwrap();
        stop_smtp.await.unwrap();

        assert!(rpc("plugin/toggle", json!({"uuid":UUID,"enabled":false}))["error"].is_null());
        assert!(mailbox.account().is_err());
        assert_eq!(
            rpc("plugin/contributions", json!({}))["result"]["email"],
            false
        );
        assert!(rpc("plugin/toggle", json!({"uuid":UUID,"enabled":true}))["error"].is_null());
        assert_eq!(
            state.mailbox().unwrap().account().unwrap().username,
            "legacy-login"
        );
        let (address, secret): (String, bool) = app
            .query_row(
                "SELECT value,secret FROM plugin_configs WHERE plugin_uuid=?1 AND key='address'",
                [UUID],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((address, secret), ("owner@example.org".into(), false));
        assert!(
            rpc(
                "plugin/saveEmail",
                json!({"uuid":UUID,"changes":{"password":"fresh-fixture"}})
            )["error"]
                .is_null()
        );
        let (encoded, secret): (String, bool) = app
            .query_row(
                "SELECT value,secret FROM plugin_configs WHERE plugin_uuid=?1 AND key='password'",
                [UUID],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert!(secret && encoded.starts_with("enc:v1:") && !encoded.contains("fresh-fixture"));
        assert_eq!(
            state.mailbox().unwrap().account().unwrap().password,
            "fresh-fixture"
        );

        // The same plugin RPCs remain unavailable outside the desktop host.
        let mobile = Runtime::new(home.path().into(), Some(db)).with_mobile_mail();
        assert!(
            mobile
                .background_request(request.to_string().as_bytes(), Arc::new(|_| {}))
                .is_none()
        );
    }
}
