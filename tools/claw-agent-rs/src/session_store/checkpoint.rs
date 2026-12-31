//! sessions.messages is a materialized model checkpoint. The append-only
//! transcript also serves as its durable tail while a turn is running.
//! Replacing the snapshot (including compaction) consumes the tail atomically.
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::Value;

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS checkpoint_tail (
 session_id TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
 first_sequence INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS transcript_session_seq ON transcript(session_id,sequence);
CREATE TRIGGER IF NOT EXISTS checkpoint_consumed AFTER UPDATE OF messages ON sessions
BEGIN DELETE FROM checkpoint_tail WHERE session_id=NEW.id; END;";

pub(crate) fn append(
    tx: &Transaction<'_>,
    session: &str,
    records: &[Value],
) -> rusqlite::Result<()> {
    if records.is_empty() {
        return Ok(());
    }
    let mut insert =
        tx.prepare("INSERT INTO transcript(session_id,message_id,body) VALUES(?,?,?)")?;
    for (index, message) in records.iter().enumerate() {
        let sequence = insert.insert(params![
            session,
            message["ID"].as_str(),
            message.to_string()
        ])?;
        if index == 0 {
            tx.execute(
                "INSERT INTO checkpoint_tail VALUES(?,?) ON CONFLICT(session_id) DO NOTHING",
                (session, sequence),
            )?;
        }
    }
    Ok(())
}

// Callers hold a read or write transaction covering the base and its tail.
pub(crate) fn merge(db: &Connection, session: &str, mut base: String) -> rusqlite::Result<String> {
    if !crate::history::has_table(db, "checkpoint_tail")? {
        return Ok(base);
    }
    let first: Option<i64> = db
        .query_row(
            "SELECT first_sequence FROM checkpoint_tail WHERE session_id=?",
            [session],
            |r| r.get(0),
        )
        .optional()?;
    let Some(first) = first else { return Ok(base) };
    let mut statement = db.prepare(
        "SELECT body FROM transcript WHERE session_id=? AND sequence>=? ORDER BY sequence",
    )?;
    let mut rows = statement.query((session, first))?;
    if base.trim() == "null" {
        base = "[]".into();
    }
    base.truncate(base.trim_end().len());
    if base.pop() != Some(']') || !base.trim_start().starts_with('[') {
        return Err(rusqlite::Error::InvalidQuery);
    }
    let mut needs_comma = base.trim() != "[";
    while let Some(row) = rows.next()? {
        if needs_comma {
            base.push(',');
        }
        base.push_str(
            row.get_ref(0)?
                .as_str()
                .map_err(|_| rusqlite::Error::InvalidQuery)?,
        );
        needs_comma = true;
    }
    base.push(']');
    Ok(base)
}

pub(crate) fn flush(tx: &Transaction<'_>, session: &str, now: i64) -> rusqlite::Result<()> {
    let base: Option<String> = tx
        .query_row(
            "SELECT messages FROM sessions JOIN checkpoint_tail ON id=session_id WHERE id=?",
            [session],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(base) = base {
        let merged = merge(tx, session, base)?;
        tx.execute(
            "UPDATE sessions SET messages=?,updated_at=? WHERE id=?",
            params![merged, now, session],
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn durable_tail_survives_reopen_rollback_and_compaction() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("sessions.db");
        let mut db = Connection::open(&path).unwrap();
        db.execute_batch("CREATE TABLE sessions(id TEXT PRIMARY KEY, messages TEXT, updated_at INTEGER,config TEXT,workdir TEXT);
        CREATE TABLE transcript(session_id TEXT, message_id TEXT,body TEXT,sequence INTEGER PRIMARY KEY AUTOINCREMENT, UNIQUE(session_id,message_id));
        INSERT INTO sessions VALUES('a','[]',0,'{}',''),('b','[]',0,'{}','');
        CREATE TABLE writes(bytes INTEGER);
        CREATE TRIGGER measure AFTER UPDATE OF messages ON sessions BEGIN INSERT INTO writes VALUES(length(NEW.messages)); END;").unwrap();
        db.execute_batch(SCHEMA).unwrap();
        let mut baseline = Vec::new();
        let mut old_bytes = 0;
        for n in 0..64 {
            let record = json!({"ID":n.to_string(),"Content":"x".repeat(4096)});
            let tx = db.transaction().unwrap();
            append(&tx, "a", std::slice::from_ref(&record)).unwrap();
            if n == 12 {
                append(&tx, "b", std::slice::from_ref(&record)).unwrap();
            }
            tx.commit().unwrap();
            baseline.push(record);
            old_bytes += serde_json::to_vec(&baseline).unwrap().len();
        }
        drop(db);
        let mut db = Connection::open(&path).unwrap();
        let read = |db: &Connection, session| crate::context::snapshot(db, session).unwrap_or_else(|e| panic!("{}",e.message)).1;
        assert_eq!(read(&db, "a"), baseline);
        assert_eq!(read(&db, "b"), baseline[12..13]);
        let tx = db.transaction().unwrap();
        assert!(append(&tx, "a", &[json!({"ID":"new"}), baseline[0].clone()]).is_err());
        tx.rollback().unwrap();
        let tx = db.transaction().unwrap();
        flush(&tx, "a", 1).unwrap();
        flush(&tx, "a", 2).unwrap();
        tx.commit().unwrap();
        let (writes, bytes): (usize, usize) = db
            .query_row("SELECT count(*),sum(bytes) FROM writes", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        eprintln!("checkpoint writes 64 -> {writes}, serialized bytes {old_bytes} -> {bytes}");
        assert_eq!(writes, 1);
        assert_eq!(bytes, serde_json::to_vec(&baseline).unwrap().len());
        assert_eq!(read(&db, "a"), baseline);
        db.execute("UPDATE sessions SET messages='[{}]' WHERE id='b'", [])
            .unwrap();
        assert_eq!(read(&db, "b"), vec![json!({})]);
        let tx = db.transaction().unwrap();
        append(&tx, "b", &[json!({"ID":"after"})]).unwrap();
        tx.commit().unwrap();
        assert_eq!(read(&db, "b"), vec![json!({}), json!({"ID":"after"})]);
    }
}
