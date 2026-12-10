use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde_json::{Map, Value, json};

mod bundle;
pub(crate) mod settings;

pub(crate) use bundle::{install, normalize_permissions, remove};

pub(crate) const PLUGINS: &str = "
CREATE TABLE IF NOT EXISTS plugins (
    id INTEGER PRIMARY KEY AUTOINCREMENT, uuid TEXT NOT NULL, plugin_id TEXT,
    source TEXT NOT NULL DEFAULT 'local', name TEXT NOT NULL, description TEXT,
    version TEXT, install_dir TEXT NOT NULL, manifest TEXT, enabled NUMERIC NOT NULL,
    created_at DATETIME, updated_at DATETIME
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_plugins_uuid ON plugins(uuid);
CREATE INDEX IF NOT EXISTS idx_plugins_plugin_id ON plugins(plugin_id);";

const ERROR: &str = "无法读取或更新已安装的桌面插件";

pub(crate) struct Skill {
    pub(crate) plugin_name: String,
    pub(crate) plugin_uuid: String,
    pub(crate) path: PathBuf,
    pub(crate) location: PathBuf,
}

struct Plugin {
    uuid: String,
    id: String,
    name: String,
    description: String,
    version: String,
    root: PathBuf,
    enabled: bool,
    manifest: Value,
}

impl Plugin {
    fn supported(&self) -> bool {
        let os = match std::env::consts::OS {
            "macos" => "darwin",
            os => os,
        };
        let hosts = &self.manifest["runtime"]["os"];
        self.manifest.is_object()
            && self.manifest["schema_version"]
                .as_i64()
                .is_none_or(|version| version <= 1)
            && (empty(hosts)
                || hosts.as_array().is_some_and(|values| {
                    values.iter().any(|value| {
                        value
                            .as_str()
                            .is_some_and(|value| value.trim().eq_ignore_ascii_case(os))
                    })
                }))
            && ["tools", "channels"]
                .iter()
                .all(|key| empty(&self.manifest["contributes"][key]))
    }
}

fn empty(value: &Value) -> bool {
    value.is_null()
        || value.as_array().is_some_and(Vec::is_empty)
        || value.as_object().is_some_and(Map::is_empty)
}

#[derive(Default)]
pub(crate) struct Installed {
    views: Vec<Value>,
    pub(crate) skills: Vec<Skill>,
    pub(crate) mcp: Vec<Value>,
}

fn open(path: &Path, flags: OpenFlags) -> Result<Option<Connection>, String> {
    if !path.try_exists().map_err(|_| ERROR)? {
        return Ok(None);
    }
    let db = Connection::open_with_flags(path, flags).map_err(|_| ERROR)?;
    db.busy_timeout(Duration::from_secs(5)).map_err(|_| ERROR)?;
    Ok(Some(db))
}

pub(crate) fn has_table(db: &Connection, table: &str) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?1)",
        [table],
        |row| row.get(0),
    )
}

fn plugins(db: &Connection) -> rusqlite::Result<Vec<Plugin>> {
    if !has_table(db, "plugins")? {
        return Ok(Vec::new());
    }
    let mut statement = db.prepare(
        "SELECT uuid, COALESCE(plugin_id,''), name, COALESCE(description,''), COALESCE(version,''),
                install_dir, enabled, COALESCE(manifest,'')
         FROM plugins WHERE source='local' ORDER BY name,id",
    )?;
    let rows = statement.query_map([], |row| {
        let root: String = row.get(5)?;
        let manifest: String = row.get(7)?;
        Ok(Plugin {
            uuid: row.get(0)?,
            id: row.get(1)?,
            name: row.get(2)?,
            description: row.get(3)?,
            version: row.get(4)?,
            root: root.into(),
            enabled: row.get(6)?,
            manifest: serde_json::from_str(&manifest).unwrap_or_default(),
        })
    })?;
    rows.collect()
}

impl Installed {
    pub(crate) fn read(path: &Path) -> Result<Self, String> {
        let Some(db) = open(path, OpenFlags::SQLITE_OPEN_READ_ONLY)? else {
            return Ok(Self::default());
        };
        let snapshot = db.unchecked_transaction().map_err(|_| ERROR)?;
        Self::from_db(path, &snapshot).map_err(|_| ERROR.into())
    }

    fn from_db(db_path: &Path, db: &Connection) -> rusqlite::Result<Self> {
        let mut result = Self::default();
        let mut skills = if has_table(db, "skills")? {
            Some(db.prepare(
                "SELECT install_dir,enabled,permissions FROM skills WHERE plugin_uuid=?1 ORDER BY name,id",
            )?)
        } else {
            None
        };
        let mut servers = if has_table(db, "mcp_servers")? {
            Some(db.prepare(
                "SELECT uuid,name,transport,endpoint,args,env,headers,enabled
                 FROM mcp_servers WHERE plugin_uuid=?1 ORDER BY id",
            )?)
        } else {
            None
        };
        for plugin in plugins(db)?.into_iter().filter(Plugin::supported) {
            let Ok(fields) = settings::definitions(&plugin.manifest) else {
                continue;
            };
            let values = settings::Values::read(db, &plugin.uuid, &fields)?;
            let missing = values.missing(db_path, &fields);
            let ready = plugin.enabled && missing.is_empty();
            let mut permissions = strings(&plugin.manifest["permissions"])
                .into_iter()
                .collect::<BTreeSet<_>>();
            let root = plugin
                .root
                .is_absolute()
                .then(|| fs::canonicalize(&plugin.root).ok())
                .flatten();
            let mut skill_count = 0;
            if let Some(statement) = &mut skills {
                let mut rows = statement.query([&plugin.uuid])?;
                while let Some(row) = rows.next()? {
                    skill_count += 1;
                    permissions.extend(strings(&stored_json(row.get(2)?)));
                    if !ready || !row.get::<_, bool>(1)? {
                        continue;
                    }
                    let path = PathBuf::from(row.get::<_, String>(0)?);
                    if path.is_absolute()
                        && let Some(root) = &root
                        && let Ok(location) = fs::canonicalize(&path)
                        && location.starts_with(root)
                    {
                        result.skills.push(Skill {
                            plugin_name: plugin.name.clone(),
                            plugin_uuid: plugin.uuid.clone(),
                            path,
                            location,
                        });
                    }
                }
            }
            let mut mcp_count = 0;
            if let Some(statement) = &mut servers {
                let mut rows = statement.query([&plugin.uuid])?;
                while let Some(row) = rows.next()? {
                    let transport: String = row.get(2)?;
                    let (transport, field, permission) = match transport.as_str() {
                        "stdio" => ("stdio", "command", "process.execute"),
                        "streamable_http" => ("http", "url", "network.access"),
                        _ => continue,
                    };
                    mcp_count += 1;
                    permissions.insert(permission.into());
                    if ready && row.get::<_, bool>(7)? {
                        let id: String = row.get(0)?;
                        let mut server = json!({
                            "id": format!("plugin:{id}"), "label": row.get::<_, String>(1)?,
                            "transport":transport,"enabled":true
                        });
                        server[field] = json!(row.get::<_, String>(3)?);
                        for (column, key) in [(4, "args"), (5, "env"), (6, "headers")] {
                            let value = stored_json(row.get(column)?);
                            if !value.is_null() {
                                server[key] = value;
                            }
                        }
                        result.mcp.push(server);
                    }
                }
            }
            if skill_count > 0 || mcp_count > 0 {
                result.views.push(json!({
                    "uuid":plugin.uuid,"pluginId":plugin.id,"name":plugin.name,
                    "description":plugin.description,"version":plugin.version,"source":"local",
                    "enabled":plugin.enabled,"permissions":permissions,"skills":skill_count,"mcp":mcp_count,
                    "tools":0,"channels":0,"connections":[],"missingConfig":missing
                }));
            }
        }
        Ok(result)
    }

    pub(crate) fn list(self) -> Vec<Value> {
        self.views
    }

    pub(crate) fn contributions(&self, email: bool) -> Value {
        let mut mcp = Map::new();
        let mut conflicts = BTreeSet::new();
        for server in &self.mcp {
            if let Some(name) = server["label"].as_str()
                && mcp.insert(name.to_owned(), json!({})).is_some()
            {
                conflicts.insert(name);
            }
        }
        let skills = self
            .skills
            .iter()
            .map(|skill| {
                json!({
                    "dir":skill.path,"pluginName":skill.plugin_name,"pluginUuid":skill.plugin_uuid
                })
            })
            .collect::<Vec<_>>();
        json!({"mcpServers":mcp,"mcpConflicts":conflicts,"skills":skills,"computerUse":false,"email":email})
    }
}

pub(crate) fn executable_record(
    db_path: &Path,
    uuid: &str,
    skill: &Path,
) -> Result<Option<Value>, String> {
    let Some(db) = open(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)? else {
        return Ok(None);
    };
    let has_definition: bool = db
        .query_row(
            "SELECT count(*)=4 FROM pragma_table_info('skills')
           WHERE name IN ('main_file','config','tool_defs','permissions')",
            [],
            |row| row.get(0),
        )
        .map_err(|_| ERROR)?;
    if !has_definition {
        return Ok(None);
    }
    let path = skill.to_str().ok_or("技能路径无效")?;
    db.query_row(
        "SELECT main_file, config, tool_defs, permissions FROM skills
           WHERE plugin_uuid=?1 AND install_dir=?2 AND enabled AND COALESCE(main_file,'')<>'' ORDER BY id LIMIT 1",
        params![uuid,path],
        |row| Ok(json!({
            "main":row.get::<_, String>(0)?,
            "config":stored_json(row.get(1)?),
            "tools":stored_json(row.get(2)?),
            "permissions":stored_json(row.get(3)?)
        })),
    ).optional().map_err(|_| ERROR.into())
}

fn stored_json(value: Option<String>) -> Value {
    value
        .and_then(|value| serde_json::from_str(&value).ok())
        .unwrap_or_default()
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

pub(crate) fn toggle(path: &Path, uuid: &str, enabled: bool) -> Result<bool, String> {
    let Some(mut db) = open(path, OpenFlags::SQLITE_OPEN_READ_WRITE)? else {
        return Ok(false);
    };
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| ERROR)?;
    let installed = Installed::from_db(path, &tx).map_err(|_| ERROR)?;
    let Some(view) = installed.views.iter().find(|plugin| plugin["uuid"] == uuid) else {
        return Ok(false);
    };
    if enabled
        && let Some(missing) = view["missingConfig"]
            .as_array()
            .filter(|values| !values.is_empty())
    {
        let names = missing
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("、");
        return Err(format!("请填写插件的必填配置：{names}"));
    }
    let now = chrono::Utc::now().to_rfc3339();
    tx.execute(
        "UPDATE plugins SET enabled=?1,updated_at=?2 WHERE uuid=?3",
        params![enabled, now, uuid],
    )
    .map_err(|_| ERROR)?;
    if has_table(&tx, "skills").map_err(|_| ERROR)? {
        tx.execute(
            "UPDATE skills SET enabled=?1,updated_at=?2 WHERE plugin_uuid=?3",
            params![enabled, now, uuid],
        )
        .map_err(|_| ERROR)?;
    }
    if has_table(&tx, "mcp_servers").map_err(|_| ERROR)? {
        tx.execute(
            "UPDATE mcp_servers SET enabled=?1,updated_at=?2 WHERE plugin_uuid=?3
           AND transport IN ('stdio','streamable_http')",
            params![enabled, now, uuid],
        )
        .map_err(|_| ERROR)?;
    }
    tx.commit().map_err(|_| ERROR)?;
    Ok(true)
}
