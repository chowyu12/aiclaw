use std::{path::Path, time::Duration};

use chrono::{DateTime, Local, Utc};
use rusqlite::{Connection, OpenFlags};
use serde::Serialize;

#[derive(Serialize)]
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
}

// Match the existing wire representation: local RFC 3339 with no trailing fractional zeros.
fn format_timestamp(column: usize, millis: i64) -> rusqlite::Result<String> {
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
    let database = data_home.join("sessions.db");
    let connection = match Connection::open_with_flags(&database, OpenFlags::SQLITE_OPEN_READ_ONLY)
    {
        Ok(connection) => connection,
        Err(_) if std::fs::exists(&database).is_ok_and(|exists| !exists) => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    connection.busy_timeout(Duration::from_secs(5))?;
    let has_archive_column: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('sessions') WHERE name = 'archived_at')",
        [],
        |row| row.get(0),
    )?;
    let columns = "id, title, created_at, updated_at, workdir, model, turn_count,
                   COALESCE(json_extract(config, '$.parentId'), '')";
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
    statement
        .query_map([], |row| {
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
            })
        })?
        .collect()
}
