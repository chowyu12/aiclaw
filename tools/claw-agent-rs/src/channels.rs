use std::{
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex},
    time::Duration,
};

use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};

use crate::{
    desktop_plugins::{
        PLUGINS, has_table,
        settings::{self, Values},
    },
    plugin_configs::{self, Key},
};

mod bindings;
mod dingtalk;
mod feishu;
mod media;
mod schema;
mod socket;
mod stream_inbox;
pub(crate) mod telegram;
mod wechat;
mod wecom;
mod workers;
pub(crate) use bindings::Route;

#[derive(Default)]
pub(crate) struct InboundMedia {
    pub(crate) images: Vec<String>,
    pub(crate) files: Vec<(String, Vec<u8>)>,
}

const ERROR: &str = "无法读取或保存消息渠道";
const NOT_FOUND: &str = "找不到渠道插件或连接";

struct Bundle {
    uuid: &'static str,
    manifest: Value,
}

static BUNDLES: LazyLock<Vec<Bundle>> = LazyLock::new(|| {
    [
        (
            "440d7d8a-0672-5ee7-a0b8-088c0ca201b6",
            include_str!("../../../assets/bundled-plugins/dingtalk/plugin.json"),
        ),
        (
            "d1862d79-492c-515a-83e9-234cc83ee71a",
            include_str!("../../../assets/bundled-plugins/feishu/plugin.json"),
        ),
        (
            "fa92674e-9103-55f4-892b-08e590d18975",
            include_str!("../../../assets/bundled-plugins/telegram/plugin.json"),
        ),
        (
            "06fc568e-2acb-50b7-85df-081b738f61b3",
            include_str!("../../../assets/bundled-plugins/wechat/plugin.json"),
        ),
        (
            "5b2dd864-9c00-53ad-a5fa-54be53cd65bb",
            include_str!("../../../assets/bundled-plugins/wecom/plugin.json"),
        ),
    ]
    .into_iter()
    .map(|(uuid, manifest)| Bundle {
        uuid,
        manifest: serde_json::from_str(manifest).expect("valid bundled channel manifest"),
    })
    .collect()
});

impl Bundle {
    fn id(&self) -> &str {
        self.manifest["id"].as_str().expect("bundled plugin ID")
    }

    fn name(&self) -> &str {
        self.manifest["name"].as_str().expect("bundled plugin name")
    }

    fn channel(&self) -> &str {
        self.manifest["contributes"]["channels"][0]["id"]
            .as_str()
            .expect("bundled channel ID")
    }
}

struct Plugin {
    uuid: String,
    enabled: bool,
    bundle: &'static Bundle,
    persisted: bool,
}

#[derive(Clone)]
pub(crate) struct Store(
    PathBuf,
    Arc<Mutex<std::collections::BTreeMap<String, Value>>>,
    tokio_util::sync::CancellationToken,
    Arc<wechat::Logins>,
);

struct Account {
    uuid: String,
    name: String,
    owner: String,
}

impl Store {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self(
            path,
            Default::default(),
            Default::default(),
            Default::default(),
        )
    }

    pub(crate) fn migrate_existing(&self) -> Result<(), String> {
        if !self.0.try_exists().map_err(|_| ERROR)? {
            return Ok(());
        }
        // A previous process may have stopped with a WAL that SQLite needs to recover.
        let db = Connection::open_with_flags(&self.0, OpenFlags::SQLITE_OPEN_READ_WRITE)
            .map_err(|_| ERROR)?;
        db.busy_timeout(Duration::from_secs(5)).map_err(|_| ERROR)?;
        let migrated: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='index' AND name='idx_channel_binding_conn_key')",
                [],
                |row| row.get(0),
            )
            .map_err(|_| ERROR)?;
        let migration_needed = !migrated
            && has_table(&db, "plugins").map_err(|_| ERROR)?
            && (has_table(&db, "plugin_configs").map_err(|_| ERROR)?
                || has_table(&db, "channel_bindings").map_err(|_| ERROR)?);
        drop(db);
        if migration_needed {
            self.write(|_| Ok(()))?;
        }
        Ok(())
    }

    fn open(&self, write: bool) -> Result<Option<Connection>, String> {
        let flags = if write {
            let parent = self
                .0
                .parent()
                .filter(|path| !path.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            std::fs::create_dir_all(parent).map_err(|_| ERROR)?;
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE
        } else {
            if !self.0.try_exists().map_err(|_| ERROR)? {
                return Ok(None);
            }
            OpenFlags::SQLITE_OPEN_READ_ONLY
        };
        let db = Connection::open_with_flags(&self.0, flags).map_err(|_| ERROR)?;
        db.busy_timeout(Duration::from_secs(5)).map_err(|_| ERROR)?;
        Ok(Some(db))
    }

    fn write<T>(&self, action: impl FnOnce(&Connection) -> Result<T, String>) -> Result<T, String> {
        let mut db = self.open(true)?.ok_or(ERROR)?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| ERROR)?;
        tx.execute_batch(PLUGINS).map_err(|_| ERROR)?;
        plugin_configs::ensure_schema(&tx)?;
        schema::ensure(&tx)?;
        let result = action(&tx)?;
        tx.commit().map_err(|_| ERROR)?;
        Ok(result)
    }

    pub(crate) fn views(&self) -> Result<Vec<Value>, String> {
        let db = self.open(false)?;
        let snapshot = db
            .as_ref()
            .map(Connection::unchecked_transaction)
            .transpose()
            .map_err(|_| ERROR)?;
        let db = snapshot.as_deref();
        BUNDLES.iter().map(|bundle| {
            let plugin = resolve(db, bundle)?;
            let rows = match db {
                Some(db) if plugin.persisted => accounts(db, &plugin.uuid)?,
                _ => Vec::new(),
            };
            let connections = rows.iter().map(|account| self.view_account(db.ok_or(ERROR)?, &plugin, account))
                .collect::<Result<Vec<_>, _>>()?;
            let ready = connections.iter().any(|account| account["missingConfig"].as_array().is_some_and(Vec::is_empty));
            let missing = if ready { json!([]) } else { json!(["至少一个可用的连接"]) };
            Ok(json!({
                "uuid":plugin.uuid,"pluginId":bundle.id(),"name":bundle.name(),
                "description":bundle.manifest["description"],"version":bundle.manifest["version"],
                "source":"builtin","enabled":plugin.enabled,"permissions":bundle.manifest["permissions"],
                "connections":connections,"missingConfig":missing,"skills":0,"mcp":0,"tools":0,"channels":1,"transportAvailable":matches!(bundle.channel(),"telegram"|"wechat"|"dingtalk"|"feishu"|"wecom"),"textOnly":matches!(bundle.channel(),"telegram"|"wechat"|"dingtalk"|"feishu"|"wecom")
            }))
        }).collect()
    }

    fn view_account(
        &self,
        db: &Connection,
        plugin: &Plugin,
        account: &Account,
    ) -> Result<Value, String> {
        let fields = settings::definitions(&plugin.bundle.manifest)?;
        let values =
            Values::read_scope(db, &plugin.uuid, &account.uuid, &fields).map_err(|_| ERROR)?;
        Ok(
            json!({"uuid":account.uuid,"name":account.name,"missingConfig":values.missing(&self.0,&fields)}),
        )
    }

    pub(crate) fn fields(&self, uuid: &str, connection: &str) -> Result<Option<Value>, String> {
        let Some(db) = self.open(false)? else {
            return Ok(None);
        };
        let snapshot = db.unchecked_transaction().map_err(|_| ERROR)?;
        let Some(plugin) = lookup(&snapshot, uuid)? else {
            return Ok(None);
        };
        account_for(&snapshot, &plugin, connection)?;
        let definitions = settings::definitions(&plugin.bundle.manifest)?;
        let values = Values::read_scope(&snapshot, &plugin.uuid, connection, &definitions)
            .map_err(|_| ERROR)?;
        Ok(Some(values.fields(&self.0, &definitions)))
    }

    pub(crate) fn set(
        &self,
        uuid: &str,
        connection: &str,
        key: &str,
        value: &str,
    ) -> Result<bool, String> {
        self.set_many(uuid, connection, &[(key, value)])
    }

    pub(crate) fn set_many(
        &self,
        uuid: &str,
        connection: &str,
        changes: &[(&str, &str)],
    ) -> Result<bool, String> {
        let db = self.open(false)?;
        let known = match db.as_ref() {
            Some(db) => lookup(db, uuid)?.is_some(),
            None => false,
        };
        if !known {
            return Ok(false);
        }
        self.write(|db| {
            let plugin = lookup(db, uuid)?.ok_or(NOT_FOUND)?;
            account_for(db, &plugin, connection)?;
            let fields = settings::definitions(&plugin.bundle.manifest)?;
            for &(key, value) in changes {
                settings::write_scope(
                    &self.0, db, Key(&plugin.uuid, connection, key.trim()), value, &fields, plugin.enabled,
                )?;
            }
            Ok(true)
        })
    }

    pub(crate) fn toggle(&self, uuid: &str, enabled: bool) -> Result<bool, String> {
        let Some(db) = self.open(false)? else {
            return if BUNDLES.iter().any(|bundle| bundle.uuid == uuid) {
                if enabled {
                    Err("请先添加并配置渠道连接".into())
                } else {
                    Ok(true)
                }
            } else {
                Ok(false)
            };
        };
        if lookup(&db, uuid)?.is_none() {
            return Ok(false);
        }
        self.write(|db| {
            let plugin = lookup(db, uuid)?.ok_or(NOT_FOUND)?;
            if enabled {
                let fields = settings::definitions(&plugin.bundle.manifest)?;
                let mut ready = false;
                for account in accounts(db, &plugin.uuid)? {
                    let values = Values::read_scope(db, &plugin.uuid, &account.uuid, &fields)
                        .map_err(|_| ERROR)?;
                    if values.missing(&self.0, &fields).is_empty() {
                        ready = true;
                        break;
                    }
                }
                if !ready {
                    return Err("请先添加并配置渠道连接".into());
                }
                if !matches!(
                    plugin.bundle.channel(),
                    "telegram" | "wechat" | "dingtalk" | "feishu" | "wecom"
                ) {
                    return Err("此渠道的消息收发正在迁移".into());
                }
            }
            db.execute(
                "UPDATE plugins SET enabled=?2, updated_at=?3 WHERE uuid=?1",
                params![plugin.uuid, enabled, now()],
            )
            .map_err(|_| ERROR)?;
            Ok(true)
        })
    }

    pub(crate) fn request(&self, method: &str, params: &Value) -> Result<Value, String> {
        let field = |name| {
            params[name]
                .as_str()
                .filter(|text| !text.is_empty())
                .ok_or("缺少渠道请求参数")
        };
        match method {
            "channel/status" => {
                Ok(json!({"channels":self.1.lock().unwrap().values().cloned().collect::<Vec<_>>()}))
            }
            "channel/bindings" => bindings::view(self),
            "channel/authorize" | "channel/revoke" => {
                bindings::update(self, params, method == "channel/authorize")
            }
            "channel/connectionCreate" => {
                let uuid = field("pluginUuid")?;
                self.write(|db| {
                    let plugin = lookup(db, uuid)?.ok_or(NOT_FOUND)?;
                    persist_plugin(&self.0, db, &plugin)?;
                    let name = params["name"].as_str().unwrap_or("").trim();
                    let name = if name.is_empty() {
                        let count = accounts(db, &plugin.uuid)?.len();
                        format!(
                            "{} {}",
                            plugin.bundle.name().trim_end_matches("连接器"),
                            count + 1
                        )
                    } else {
                        validate_name(name)?;
                        name.to_owned()
                    };
                    let account = create_account(db, &plugin.uuid, &name)?;
                    self.view_account(db, &plugin, &account)
                })
            }
            "channel/connectionRename" | "channel/connectionDelete" => self.write(|db| {
                let id = field("uuid")?;
                let account = account(db, id)?.ok_or(NOT_FOUND)?;
                lookup(db, &account.owner)?.ok_or(NOT_FOUND)?;
                if method == "channel/connectionRename" {
                    let name = field("name")?.trim();
                    validate_name(name)?;
                    db.execute(
                        "UPDATE channel_connections SET name=?2, updated_at=?3 WHERE uuid=?1",
                        params![id, name, now()],
                    )
                    .map_err(|_| ERROR)?;
                } else {
                    db.execute(
                        "DELETE FROM plugin_configs WHERE plugin_uuid=?1 AND connection_id=?2",
                        params![account.owner, id],
                    )
                    .map_err(|_| ERROR)?;
                    db.execute(
                        "DELETE FROM channel_bindings WHERE plugin_uuid=?1 AND connection_id=?2",
                        params![account.owner, id],
                    )
                    .map_err(|_| ERROR)?;
                    db.execute(
                        "DELETE FROM rust_telegram_offsets WHERE connection_id=?1",
                        [id],
                    )
                    .map_err(|_| ERROR)?;
                    db.execute(
                        "DELETE FROM rust_wechat_cursors WHERE connection_id=?1",
                        [id],
                    )
                    .map_err(|_| ERROR)?;
                    db.execute(
                        "DELETE FROM rust_wechat_receipts WHERE connection_id=?1",
                        [id],
                    )
                    .map_err(|_| ERROR)?;
                    db.execute("DELETE FROM channel_connections WHERE uuid=?1", [id])
                        .map_err(|_| ERROR)?;
                }
                Ok(json!({}))
            }),
            _ => Err("未知渠道操作".into()),
        }
    }
}

fn resolve(db: Option<&Connection>, bundle: &'static Bundle) -> Result<Plugin, String> {
    let mut record = None;
    if let Some(db) = db
        && has_table(db, "plugins").map_err(|_| ERROR)?
    {
        record = db.query_row(
            "SELECT uuid, enabled FROM plugins WHERE source='builtin' AND (uuid=?1 OR plugin_id=?2)
             ORDER BY CASE uuid WHEN ?1 THEN 0 ELSE 1 END,id LIMIT 1",
             params![bundle.uuid,bundle.id()], |row| Ok((row.get(0)?,row.get(1)?))
        ).optional().map_err(|_| ERROR)?;
    }
    let persisted = record.is_some();
    let (uuid, enabled) = record.unwrap_or_else(|| (bundle.uuid.into(), false));
    Ok(Plugin {
        uuid,
        enabled,
        bundle,
        persisted,
    })
}

fn lookup(db: &Connection, uuid: &str) -> Result<Option<Plugin>, String> {
    for bundle in BUNDLES.iter() {
        let plugin = resolve(Some(db), bundle)?;
        if plugin.uuid == uuid {
            return Ok(Some(plugin));
        }
    }
    Ok(None)
}

fn persist_plugin(path: &Path, db: &Connection, plugin: &Plugin) -> Result<(), String> {
    if plugin.persisted {
        return Ok(());
    }
    let bundle = plugin.bundle;
    let now = now();
    // Go will replace this managed directory with its bundled files on rollback.
    let root = path
        .with_file_name("plugins")
        .join(format!("builtin-{}", bundle.id()));
    db.execute(
        "INSERT INTO plugins(uuid,plugin_id,source,name,description,version,install_dir,manifest,enabled,created_at,updated_at)
         VALUES(?1,?2,'builtin',?3,?4,?5,?6,?7,0,?8,?8)",
         params![plugin.uuid,bundle.id(),bundle.name(),bundle.manifest["description"].as_str(),bundle.manifest["version"].as_str(),
            root.to_str().ok_or(ERROR)?,bundle.manifest.to_string(),now],
    ).map_err(|_| ERROR)?;
    Ok(())
}

fn accounts(db: &Connection, owner: &str) -> Result<Vec<Account>, String> {
    if !has_table(db, "channel_connections").map_err(|_| ERROR)? {
        return Ok(Vec::new());
    }
    let mut statement = db.prepare("SELECT uuid,name,plugin_uuid FROM channel_connections WHERE plugin_uuid=?1 ORDER BY id").map_err(|_| ERROR)?;
    let rows = statement
        .query_map([owner], read_account)
        .map_err(|_| ERROR)?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|_| ERROR.into())
}

fn read_account(row: &rusqlite::Row<'_>) -> rusqlite::Result<Account> {
    Ok(Account {
        uuid: row.get(0)?,
        name: row.get(1)?,
        owner: row.get(2)?,
    })
}

fn account(db: &Connection, id: &str) -> Result<Option<Account>, String> {
    if !has_table(db, "channel_connections").map_err(|_| ERROR)? {
        return Ok(None);
    }
    db.query_row(
        "SELECT uuid,name,plugin_uuid FROM channel_connections WHERE uuid=?1",
        [id],
        read_account,
    )
    .optional()
    .map_err(|_| ERROR.into())
}

fn account_for(db: &Connection, plugin: &Plugin, id: &str) -> Result<Account, String> {
    account(db, id)?
        .filter(|account| account.owner == plugin.uuid)
        .ok_or_else(|| NOT_FOUND.into())
}

fn create_account(db: &Connection, owner: &str, name: &str) -> Result<Account, String> {
    let uuid = format!("k{}", uuid::Uuid::new_v4().simple());
    db.execute("INSERT INTO channel_connections(uuid,plugin_uuid,name,created_at,updated_at) VALUES (?1,?2,?3,?4,?4)",
        params![uuid,owner,name,now()]).map_err(|_| ERROR)?;
    Ok(Account {
        uuid,
        name: name.to_owned(),
        owner: owner.to_owned(),
    })
}

fn validate_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.chars().count() > 200 || name.chars().any(char::is_control) {
        Err("连接名无效".into())
    } else {
        Ok(())
    }
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339()
}
