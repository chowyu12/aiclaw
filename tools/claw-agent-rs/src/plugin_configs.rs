use std::{path::Path, time::Duration};

use chrono::Utc;
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};

use crate::credentials::{contains_encrypted_credentials, open_credential, seal_credential};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS plugin_configs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    plugin_uuid TEXT NOT NULL, connection_id TEXT NOT NULL DEFAULT '',
    key TEXT NOT NULL, value TEXT, secret NUMERIC NOT NULL, updated_at DATETIME
);";

pub(crate) struct Key<'a>(pub &'a str, pub &'a str, pub &'a str);

pub(crate) fn open(db: &Path, write: bool) -> Result<Option<Connection>, String> {
    let flags = if write {
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE
    } else {
        if !db.try_exists().map_err(|_| "无法访问插件配置库")? {
            return Ok(None);
        }
        OpenFlags::SQLITE_OPEN_READ_ONLY
    };
    let mut connection =
        Connection::open_with_flags(db, flags).map_err(|_| "无法打开插件配置库")?;
    connection
        .busy_timeout(Duration::from_secs(5))
        .map_err(|_| "无法打开插件配置库")?;
    if write {
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| "无法打开插件配置库")?;
        ensure_schema(&tx)?;
        tx.commit().map_err(|_| "无法初始化插件配置库")?;
    } else {
        let exists = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='plugin_configs')",
            [], |row| row.get::<_, bool>(0),
        ).map_err(|_| "无法读取插件配置库")?;
        if !exists {
            return Ok(None);
        }
    }
    Ok(Some(connection))
}

pub(crate) fn connection_column(db: &Connection) -> rusqlite::Result<&'static str> {
    let present = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('plugin_configs') WHERE name='connection_id')",
        [], |row| row.get::<_, bool>(0),
    )?;
    Ok(if present { "connection_id" } else { "''" })
}

pub(crate) fn ensure_schema(db: &Connection) -> Result<(), String> {
    let error = |_| "无法初始化插件配置库";
    db.execute_batch(SCHEMA).map_err(error)?;
    if connection_column(db).map_err(error)? == "''" {
        db.execute_batch(
            "ALTER TABLE plugin_configs ADD COLUMN connection_id TEXT NOT NULL DEFAULT ''",
        )
        .map_err(error)?;
    }
    db.execute_batch(
        "DROP INDEX IF EXISTS idx_plugin_config_key;
         CREATE UNIQUE INDEX IF NOT EXISTS idx_plugin_config_conn_key
            ON plugin_configs(plugin_uuid, connection_id, key);",
    )
    .map_err(error)?;
    Ok(())
}

pub(crate) fn read(
    db: &Path,
    connection: &Connection,
    Key(plugin, owner, key): Key<'_>,
) -> Result<Option<String>, String> {
    let scope = connection_column(connection).map_err(|_| "无法读取插件配置")?;
    let raw: Option<String> = connection
        .query_row(
            &format!(
                "SELECT value FROM plugin_configs WHERE plugin_uuid=?1 AND {scope}=?2 AND key=?3"
            ),
            params![plugin, owner, key],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| "无法读取插件配置")?;
    raw.map(|value| open_credential(db, &value)).transpose()
}

pub(crate) fn write(
    db: &Path,
    connection: &Connection,
    key: Key<'_>,
    value: &str,
) -> Result<(), String> {
    write_field(db, connection, key, value, true)
}

pub(crate) fn write_field(
    db: &Path,
    connection: &Connection,
    Key(plugin, owner, key): Key<'_>,
    value: &str,
    secret: bool,
) -> Result<(), String> {
    let stored = if secret {
        let create_key = !contains_encrypted_credentials(connection)?;
        seal_credential(db, value, create_key)?
    } else {
        value.to_owned()
    };
    connection
        .execute(
            "INSERT INTO plugin_configs(plugin_uuid,connection_id,key,value,secret,updated_at)
         VALUES(?1,?2,?3,?4,?5,?6)
         ON CONFLICT(plugin_uuid,connection_id,key) DO UPDATE SET
         value=excluded.value,secret=excluded.secret,updated_at=excluded.updated_at",
            params![plugin, owner, key, stored, secret, Utc::now().to_rfc3339()],
        )
        .map_err(|_| "无法保存插件配置")?;
    Ok(())
}

pub(crate) fn delete(
    connection: &Connection,
    Key(plugin, owner, key): Key<'_>,
) -> Result<(), String> {
    connection
        .execute(
            "DELETE FROM plugin_configs WHERE plugin_uuid=?1 AND connection_id=?2 AND key=?3",
            params![plugin, owner, key],
        )
        .map_err(|_| "无法删除插件配置")?;
    Ok(())
}
