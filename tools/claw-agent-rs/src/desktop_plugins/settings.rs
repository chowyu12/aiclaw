use std::{collections::BTreeMap, path::Path};

use rusqlite::{Connection, OpenFlags, TransactionBehavior};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{ERROR, Plugin, has_table, open, plugins};
use crate::{
    credentials::open_credential,
    plugin_configs::{self, Key},
};

type Definitions = BTreeMap<String, Field>;
const FIELD_ERROR: &str = "插件配置清单无效";

#[derive(Default, Deserialize)]
#[serde(default)]
pub(crate) struct Field {
    #[serde(rename = "type")]
    kind: String,
    description: String,
    pub(crate) required: bool,
    secret: bool,
}

pub(crate) fn definitions(manifest: &Value) -> Result<Definitions, String> {
    let config = &manifest["config"];
    if config.is_null() {
        return Ok(BTreeMap::new());
    }
    let fields: Definitions = serde_json::from_value(config.clone()).map_err(|_| FIELD_ERROR)?;
    if fields.keys().any(|key| {
        key.trim() != key || key.is_empty() || key.len() > 200 || key.chars().any(char::is_control)
    }) {
        return Err(FIELD_ERROR.into());
    }
    Ok(fields)
}

#[derive(Default)]
pub(crate) struct Values(BTreeMap<String, Stored>);

struct Stored {
    raw: String,
    secret: bool,
}

impl Stored {
    fn value(&self, db_path: &Path) -> Option<String> {
        if self.raw.starts_with("enc:") {
            open_credential(db_path, &self.raw).ok()
        } else {
            Some(self.raw.clone())
        }
    }
}

impl Values {
    pub(super) fn read(
        db: &Connection,
        uuid: &str,
        fields: &Definitions,
    ) -> rusqlite::Result<Self> {
        Self::read_scope(db, uuid, "", fields)
    }

    pub(crate) fn read_scope(
        db: &Connection,
        uuid: &str,
        connection: &str,
        fields: &Definitions,
    ) -> rusqlite::Result<Self> {
        if fields.is_empty() || !has_table(db, "plugin_configs")? {
            return Ok(Self::default());
        }
        let scope = plugin_configs::connection_column(db)?;
        let mut query = db.prepare(&format!(
            "SELECT key, COALESCE(value,''), secret FROM plugin_configs
             WHERE plugin_uuid=?1 AND {scope}=?2",
        ))?;
        let mut values = BTreeMap::new();
        let mut rows = query.query([uuid, connection])?;
        while let Some(row) = rows.next()? {
            let key: String = row.get(0)?;
            if fields.contains_key(&key) {
                let raw: String = row.get(1)?;
                let secret = row.get::<_, bool>(2)? || raw.starts_with("enc:");
                values.insert(key, Stored { raw, secret });
            }
        }
        Ok(Self(values))
    }

    pub(crate) fn missing<'a>(&self, db: &Path, fields: &'a Definitions) -> Vec<&'a str> {
        fields
            .iter()
            .filter_map(|(key, field)| {
                (field.required && self.value(db, key).is_none()).then_some(key.as_str())
            })
            .collect()
    }

    pub(crate) fn value(&self, db: &Path, key: &str) -> Option<String> {
        self.0
            .get(key)?
            .value(db)
            .filter(|value| !value.trim().is_empty())
    }

    fn is_secret(&self, key: &str, field: &Field) -> bool {
        field.secret || self.0.get(key).is_some_and(|stored| stored.secret)
    }

    pub(crate) fn fields(&self, db: &Path, definitions: &Definitions) -> Value {
        let fields: Vec<_> = definitions
            .iter()
            .map(|(key, field)| {
                let value = self.value(db, key);
                let secret = self.is_secret(key, field);
                let mut view = json!({
                    "key":key,"type":field.kind,"description":field.description,
                    "required":field.required,"secret":secret,"isSet":value.is_some()
                });
                if let Some(value) = value.filter(|_| !secret) {
                    view["value"] = json!(value);
                }
                view
            })
            .collect();
        json!({"fields":fields})
    }
}

fn plugin(db: &Connection, uuid: &str) -> Result<Option<Plugin>, String> {
    Ok(plugins(db)
        .map_err(|_| ERROR)?
        .into_iter()
        .find(|item| item.uuid == uuid && item.supported()))
}

pub(crate) fn read(db_path: &Path, uuid: &str, connection: &str) -> Result<Option<Value>, String> {
    let Some(db) = open(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)? else {
        return Ok(None);
    };
    let tx = db.unchecked_transaction().map_err(|_| ERROR)?;
    let Some(plugin) = plugin(&tx, uuid)? else {
        return Ok(None);
    };
    if !connection.is_empty() {
        return Err("本地插件使用插件级配置".into());
    }
    let fields = definitions(&plugin.manifest)?;
    let values = Values::read(&tx, uuid, &fields).map_err(|_| ERROR)?;
    Ok(Some(values.fields(db_path, &fields)))
}

pub(crate) fn set(
    db_path: &Path,
    uuid: &str,
    connection: &str,
    key: &str,
    value: &str,
) -> Result<(), String> {
    set_many(db_path, uuid, connection, &[(key, value)])
}

pub(crate) fn set_many(
    db_path: &Path,
    uuid: &str,
    connection: &str,
    changes: &[(&str, &str)],
) -> Result<(), String> {
    if !connection.is_empty() {
        return Err("本地插件使用插件级配置".into());
    }
    let Some(mut db) = open(db_path, OpenFlags::SQLITE_OPEN_READ_WRITE)? else {
        return Err("找不到本地插件".into());
    };
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| ERROR)?;
    let plugin = plugin(&tx, uuid)?.ok_or("找不到本地插件")?;
    let fields = definitions(&plugin.manifest)?;
    for &(key, value) in changes {
        write_scope(db_path, &tx, Key(uuid, "", key.trim()), value, &fields, plugin.enabled)?;
    }
    tx.commit().map_err(|_| ERROR.into())
}

pub(crate) fn write_scope(
    db_path: &Path,
    db: &Connection,
    Key(uuid, connection, key): Key<'_>,
    value: &str,
    fields: &Definitions,
    enabled: bool,
) -> Result<(), String> {
    let value = value.trim();
    let field = fields.get(key).ok_or("插件未声明该配置项")?;
    if value.len() > 64 * 1024 || value.contains('\0') {
        return Err("插件配置值无效或过大".into());
    }
    if value.is_empty() && field.required && enabled && connection.is_empty() {
        return Err("请先停用插件，再清除必填配置".into());
    }
    let values = Values::read_scope(db, uuid, connection, fields).map_err(|_| ERROR)?;
    plugin_configs::ensure_schema(db)?;
    let storage_key = Key(uuid, connection, key);
    if value.is_empty() {
        plugin_configs::delete(db, storage_key)
    } else {
        plugin_configs::write_field(
            db_path,
            db,
            storage_key,
            value,
            values.is_secret(key, field),
        )
    }
}

#[derive(Default)]
pub(crate) struct SkillValues {
    pub(crate) values: BTreeMap<String, String>,
    pub(crate) secrets: Vec<String>,
}

pub(crate) fn skill_values(
    db_path: &Path,
    uuid: &str,
    skill_config: &Value,
) -> Result<SkillValues, String> {
    let declared = definitions(&json!({"config":skill_config}))?;
    if declared.is_empty() {
        return Ok(SkillValues::default());
    }
    let db = open(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?.ok_or(ERROR)?;
    let tx = db.unchecked_transaction().map_err(|_| ERROR)?;
    let owner = plugin(&tx, uuid)?
        .filter(|plugin| plugin.enabled)
        .ok_or("插件已停用")?;
    let fields = definitions(&owner.manifest)?;
    let values = Values::read(&tx, uuid, &fields).map_err(|_| ERROR)?;
    if !values.missing(db_path, &fields).is_empty() {
        return Err("插件缺少必填配置".into());
    }
    let mut config = SkillValues::default();
    for (key, field) in &declared {
        match values.value(db_path, key) {
            Some(value) => {
                if values.is_secret(key, field) || fields.get(key).is_some_and(|field| field.secret)
                {
                    config.secrets.push(value.clone());
                }
                config.values.insert(key.clone(), value);
            }
            None if field.required => return Err("技能缺少必填配置".into()),
            None => {}
        }
    }
    Ok(config)
}
