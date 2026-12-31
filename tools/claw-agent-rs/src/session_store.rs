pub(crate) mod checkpoint;
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    time::Duration,
};

use chrono::{DateTime, Local, Utc};
use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, TransactionBehavior, params};
use serde::Serialize;

mod search;
pub(crate) use search::search_sessions;

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSummary {
    id: String,
    title: String,
    created_at: String,
    updated_at: String,
    workdir: String,
    model: String,
    turn_count: i64,
    #[serde(skip_serializing_if = "String::is_empty")]
    parent_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    archived_at: Option<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    snippet: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    match_item_id: String,
}

// Match the existing wire representation: local RFC 3339 with no trailing fractional zeros.
pub(crate) fn format_timestamp(column: usize, millis: i64) -> rusqlite::Result<String> {
    let time = DateTime::<Utc>::from_timestamp_millis(millis)
        .ok_or(rusqlite::Error::IntegralValueOutOfRange(column, millis))?
        .with_timezone(&Local);
    let mut result = time.format("%Y-%m-%dT%H:%M:%S").to_string();
    let fraction = time.timestamp_subsec_millis();
    if fraction != 0 {
        result.push('.');
        result.push_str(format!("{fraction:03}").trim_end_matches('0'));
    }
    if time.offset().local_minus_utc() == 0 {
        result.push('Z');
    } else {
        result.push_str(&time.format("%:z").to_string());
    }
    Ok(result)
}

pub fn list_sessions(data_home: &Path, archived: bool) -> rusqlite::Result<Vec<SessionSummary>> {
    let Some(connection) = open_read(data_home)? else {
        return Ok(Vec::new());
    };
    let has_archive_column = has_column(&connection, "archived_at")?;
    let columns = SUMMARY_COLUMNS;
    let query = match (has_archive_column, archived) {
        (true, false) => format!(
            "SELECT {columns}, NULL FROM sessions WHERE archived_at = 0 ORDER BY updated_at DESC"
        ),
        (true, true) => format!(
            "SELECT {columns}, archived_at FROM sessions WHERE archived_at > 0 ORDER BY archived_at DESC"
        ),
        (false, false) => format!("SELECT {columns}, NULL FROM sessions ORDER BY updated_at DESC"),
        (false, true) => return Ok(Vec::new()),
    };
    let mut statement = connection.prepare(&query)?;
    statement.query_map([], summary)?.collect()
}

const SUMMARY_COLUMNS: &str = "id, title, created_at, updated_at, workdir, model, turn_count,
                              COALESCE(json_extract(config, '$.parentId'), '')";

fn summary(row: &Row<'_>) -> rusqlite::Result<SessionSummary> {
    Ok(SessionSummary {
        id: row.get(0)?,
        title: row.get(1)?,
        created_at: format_timestamp(2, row.get(2)?)?,
        updated_at: format_timestamp(3, row.get(3)?)?,
        workdir: row.get(4)?,
        model: row.get(5)?,
        turn_count: row.get(6)?,
        parent_id: row.get(7)?,
        archived_at: row
            .get::<_, Option<i64>>(8)?
            .map(|millis| format_timestamp(8, millis))
            .transpose()?,
        snippet: String::new(),
        match_item_id: String::new(),
    })
}

pub(crate) fn open_read(data_home: &Path) -> rusqlite::Result<Option<Connection>> {
    let database = data_home.join("sessions.db");
    match Connection::open_with_flags(&database, OpenFlags::SQLITE_OPEN_READ_ONLY) {
        Ok(connection) => {
            connection.busy_timeout(Duration::from_secs(5))?;
            Ok(Some(connection))
        }
        Err(_) if std::fs::exists(&database).is_ok_and(|exists| !exists) => Ok(None),
        Err(error) => Err(error),
    }
}

pub(crate) fn workdir(data_home: &Path, session: &str) -> rusqlite::Result<Option<String>> {
    if session.is_empty() {
        return Ok(None);
    }
    let Some(connection) = open_read(data_home)? else {
        return Ok(None);
    };
    connection
        .query_row(
            "SELECT workdir FROM sessions WHERE id=?",
            [session],
            |row| row.get(0),
        )
        .optional()
}

pub(crate) fn active_workdir(data_home: &Path, session: &str) -> rusqlite::Result<Option<String>> {
    let Some(connection) = open_read(data_home)? else {
        return Ok(None);
    };
    let query = if has_column(&connection, "archived_at")? {
        "SELECT workdir FROM sessions WHERE id=? AND archived_at=0"
    } else {
        "SELECT workdir FROM sessions WHERE id=?"
    };
    connection
        .query_row(query, [session], |row| row.get(0))
        .optional()
}

pub(crate) fn is_active_root(data_home: &Path, session: &str) -> rusqlite::Result<bool> {
    let Some(connection) = open_read(data_home)? else {
        return Ok(false);
    };
    let archived = if has_column(&connection, "archived_at")? {
        " AND archived_at=0"
    } else {
        ""
    };
    connection.query_row(&format!(
        "SELECT EXISTS(SELECT 1 FROM sessions WHERE id=? AND COALESCE(json_extract(config,'$.parentId'),'')='' {archived})"
    ), [session], |row| row.get(0))
}

pub(crate) fn exists(data_home: &Path, session: &str) -> rusqlite::Result<bool> {
    let Some(connection) = open_read(data_home)? else {
        return Ok(false);
    };
    connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?)",
        [session],
        |row| row.get(0),
    )
}

pub(crate) fn has_column(connection: &Connection, column: &str) -> rusqlite::Result<bool> {
    connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('sessions') WHERE name = ?)",
        [column],
        |row| row.get(0),
    )
}

pub(crate) fn open_existing_for_write(data_home: &Path) -> rusqlite::Result<Option<Connection>> {
    let database = data_home.join("sessions.db");
    match Connection::open_with_flags(&database, OpenFlags::SQLITE_OPEN_READ_WRITE) {
        Ok(connection) => {
            connection.busy_timeout(Duration::from_secs(5))?;
            Ok(Some(connection))
        }
        Err(_) if std::fs::exists(&database).is_ok_and(|exists| !exists) => Ok(None),
        Err(error) => Err(error),
    }
}

pub fn normalize_title(title: &str) -> Result<&str, &'static str> {
    let title = title.trim();
    if title.is_empty() {
        return Err("会话名称不能为空");
    }
    if title.chars().count() > 200 {
        return Err("会话名称最多 200 个字符");
    }
    if title.chars().any(char::is_control) {
        return Err("会话名称不能包含换行或控制字符");
    }
    Ok(title)
}

pub fn rename(data_home: &Path, session_id: &str, title: &str) -> rusqlite::Result<bool> {
    let Some(mut connection) = open_existing_for_write(data_home)? else {
        return Ok(false);
    };
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if !has_column(&transaction, "manual_title")? {
        transaction.execute(
            "ALTER TABLE sessions ADD COLUMN manual_title TEXT NOT NULL DEFAULT ''",
            [],
        )?;
    }
    let changed = transaction.execute(
        "UPDATE sessions SET title = ?1, manual_title = ?1 WHERE id = ?2",
        params![title, session_id],
    )?;
    if changed > 0 {
        transaction.commit()?;
    }
    Ok(changed > 0)
}

pub fn archive(data_home: &Path, root_id: &str, archived: bool) -> rusqlite::Result<Vec<String>> {
    archive_with(data_home, root_id, archived, |_| {})
}

pub(crate) fn archive_with(
    data_home: &Path,
    root_id: &str,
    archived: bool,
    retire: impl FnOnce(&[String]),
) -> rusqlite::Result<Vec<String>> {
    let Some(mut connection) = open_existing_for_write(data_home)? else {
        return Ok(vec![root_id.to_owned()]);
    };
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if !has_column(&transaction, "archived_at")? {
        transaction.execute(
            "ALTER TABLE sessions ADD COLUMN archived_at INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    let order = session_tree(&transaction, root_id)?;
    let archived_at = if archived {
        Utc::now().timestamp_millis()
    } else {
        0
    };
    {
        let mut update = transaction.prepare("UPDATE sessions SET archived_at = ? WHERE id = ?")?;
        for id in &order {
            update.execute(params![archived_at, id])?;
        }
    }
    if archived {
        retire(&order);
    }
    transaction.commit()?;
    Ok(order)
}

pub(crate) fn delete(
    data_home: &Path,
    root_id: &str,
    retire: impl FnOnce(&[String]),
) -> rusqlite::Result<Vec<String>> {
    let Some(mut connection) = open_existing_for_write(data_home)? else {
        return Ok(vec![root_id.into()]);
    };
    connection.pragma_update(None, "foreign_keys", true)?;
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let order = session_tree(&tx, root_id)?;
    {
        let mut delete = tx.prepare("DELETE FROM sessions WHERE id=?")?;
        for id in &order {
            delete.execute([id])?;
        }
    }
    retire(&order);
    tx.commit()?;
    Ok(order)
}

fn session_tree(connection: &Connection, root_id: &str) -> rusqlite::Result<Vec<String>> {
    let mut query = connection.prepare(
        "SELECT id, json_extract(config, '$.parentId') FROM sessions ORDER BY updated_at DESC",
    )?;
    let mut children = HashMap::<String, Vec<String>>::new();
    for row in query.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
    })? {
        let (id, parent) = row?;
        if let Some(parent) = parent.filter(|value| !value.is_empty()) {
            children.entry(parent).or_default().push(id);
        }
    }

    // The existing API returns descendants before parents in depth-first order.
    let mut pending = vec![(root_id.to_owned(), false)];
    let mut seen = HashSet::new();
    let mut order = Vec::new();
    while let Some((id, visited_children)) = pending.pop() {
        if visited_children {
            order.push(id);
        } else if seen.insert(id.clone()) {
            let descendants = children.remove(&id);
            pending.push((id, true));
            if let Some(descendants) = descendants {
                pending.extend(descendants.into_iter().rev().map(|child| (child, false)));
            }
        }
    }
    Ok(order)
}
