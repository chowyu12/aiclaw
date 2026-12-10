use rusqlite::{Connection, params};

use super::{BUNDLES, ERROR, accounts, create_account, resolve};

const TABLES: &str = "
CREATE TABLE IF NOT EXISTS channel_connections (
    id INTEGER PRIMARY KEY AUTOINCREMENT, uuid TEXT NOT NULL, plugin_uuid TEXT NOT NULL,
    name TEXT NOT NULL, created_at DATETIME, updated_at DATETIME
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_channel_connections_uuid ON channel_connections(uuid);
CREATE INDEX IF NOT EXISTS idx_channel_connections_plugin_uuid ON channel_connections(plugin_uuid);
CREATE TABLE IF NOT EXISTS channel_bindings (
    id INTEGER PRIMARY KEY AUTOINCREMENT, plugin_uuid TEXT NOT NULL, channel_id TEXT NOT NULL,
    connection_id TEXT NOT NULL DEFAULT '', external_key TEXT NOT NULL, display_name TEXT,
    thread_uuid TEXT, provider_id INTEGER, model_name TEXT, allowed NUMERIC NOT NULL,
    approval_policy TEXT NOT NULL DEFAULT 'never', allowed_tools TEXT, last_message DATETIME,
    created_at DATETIME, updated_at DATETIME
);
CREATE TABLE IF NOT EXISTS rust_telegram_offsets (
    connection_id TEXT PRIMARY KEY, bot_key TEXT NOT NULL, next_offset INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS rust_wechat_cursors (
    connection_id TEXT PRIMARY KEY, bot_key TEXT NOT NULL, cursor TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS rust_wechat_receipts (
    id INTEGER PRIMARY KEY, connection_id TEXT NOT NULL, bot_key TEXT NOT NULL, event_key TEXT NOT NULL,
    UNIQUE(connection_id, bot_key, event_key)
);
CREATE INDEX IF NOT EXISTS idx_rust_wechat_receipts_conn ON rust_wechat_receipts(connection_id,id);
CREATE TABLE IF NOT EXISTS rust_channel_receipts (
    id INTEGER PRIMARY KEY, connection_id TEXT NOT NULL, channel_id TEXT NOT NULL,
    account_key TEXT NOT NULL, event_key TEXT NOT NULL,
    UNIQUE(connection_id, channel_id, account_key, event_key)
);
CREATE INDEX IF NOT EXISTS idx_rust_channel_receipts_conn ON rust_channel_receipts(connection_id, channel_id, id);";

pub(super) fn ensure(db: &Connection) -> Result<(), String> {
    let error = |_| ERROR;
    db.execute_batch(TABLES).map_err(error)?;
    for (column, migration) in [
        (
            "connection_id",
            "ALTER TABLE channel_bindings ADD COLUMN connection_id TEXT NOT NULL DEFAULT ''",
        ),
        (
            "approval_policy",
            "ALTER TABLE channel_bindings ADD COLUMN approval_policy TEXT NOT NULL DEFAULT 'never'",
        ),
        (
            "allowed_tools",
            "ALTER TABLE channel_bindings ADD COLUMN allowed_tools TEXT",
        ),
    ] {
        let exists: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('channel_bindings') WHERE name=?1)",
                [column],
                |row| row.get(0),
            )
            .map_err(error)?;
        if !exists {
            db.execute_batch(migration).map_err(error)?;
        }
    }
    db.execute_batch(
        "DROP INDEX IF EXISTS idx_channel_binding_key;
         CREATE UNIQUE INDEX IF NOT EXISTS idx_channel_binding_conn_key
             ON channel_bindings(plugin_uuid,channel_id,connection_id,external_key);
         CREATE INDEX IF NOT EXISTS idx_channel_bindings_thread_uuid ON channel_bindings(thread_uuid);"
    ).map_err(error)?;
    for bundle in BUNDLES.iter() {
        let plugin = resolve(Some(db), bundle)?;
        if !plugin.persisted {
            continue;
        }
        let old: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM plugin_configs WHERE plugin_uuid=?1 AND connection_id='')
                 OR EXISTS(SELECT 1 FROM channel_bindings WHERE plugin_uuid=?1 AND connection_id='')",
            [&plugin.uuid], |row| row.get(0),
        ).map_err(error)?;
        if !old {
            continue;
        }
        let name = bundle.name().trim_end_matches("连接器");
        let existing = accounts(db, &plugin.uuid)?;
        let name = if existing.is_empty() {
            name.into()
        } else {
            format!("{} {}", name, existing.len() + 1)
        };
        let account = create_account(db, &plugin.uuid, &name)?;
        db.execute(
            "UPDATE plugin_configs SET connection_id=?2 WHERE plugin_uuid=?1 AND connection_id=''",
            params![plugin.uuid, account.uuid],
        )
        .map_err(error)?;
        db.execute("UPDATE channel_bindings SET connection_id=?2 WHERE plugin_uuid=?1 AND connection_id=''",
            params![plugin.uuid,account.uuid]).map_err(error)?;
    }
    Ok(())
}
