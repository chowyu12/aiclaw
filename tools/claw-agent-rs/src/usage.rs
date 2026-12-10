use std::{collections::BTreeMap, path::Path};

use jiff::{Timestamp, ToSpan, civil::Time, tz::TimeZone};
use rusqlite::{Connection, Row, Transaction, params};
use serde_json::{Value, json};

use crate::{chat_model::Tokens, history::has_table, session_store::open_read};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS usage_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    at INTEGER NOT NULL,
    session_id TEXT NOT NULL DEFAULT '',
    kind TEXT NOT NULL,
    model TEXT NOT NULL DEFAULT '',
    input INTEGER NOT NULL DEFAULT 0,
    output INTEGER NOT NULL DEFAULT 0,
    total INTEGER NOT NULL DEFAULT 0,
    tool TEXT NOT NULL DEFAULT '',
    source TEXT NOT NULL DEFAULT '',
    detail TEXT NOT NULL DEFAULT '',
    failed INTEGER NOT NULL DEFAULT 0,
    duration_ms INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS usage_events_at ON usage_events(at);
";

pub(crate) enum Operation {
    Model { name: String, tokens: Tokens },
    Tool { name: String, source: String },
}

pub(crate) struct Event {
    pub(crate) at: i64,
    pub(crate) operation: Operation,
    pub(crate) detail: String,
    pub(crate) failed: bool,
    pub(crate) duration_ms: i64,
}

pub(crate) fn append(
    transaction: &mut Transaction<'_>,
    session: &str,
    events: &[Event],
) -> rusqlite::Result<()> {
    if events.is_empty() {
        return Ok(());
    }
    // A statistics failure must not roll back the conversation checkpoint.
    let savepoint = transaction.savepoint()?;
    savepoint.execute_batch(SCHEMA)?;
    {
        let mut insert = savepoint.prepare(
            "INSERT INTO usage_events (at,session_id,kind,model,input,output,total,tool,source,detail,failed,duration_ms)
             VALUES (?,?,?,?,?,?,?,?,?,?,?,?)",
        )?;
        for event in events {
            let (kind, model, tokens, tool, source) = match &event.operation {
                Operation::Model { name, tokens } => ("model", name.as_str(), *tokens, "", ""),
                Operation::Tool { name, source } => (
                    "tool",
                    "",
                    Tokens::default(),
                    name.as_str(),
                    source.as_str(),
                ),
            };
            insert.execute(params![
                event.at,
                session,
                kind,
                model,
                tokens.input_tokens,
                tokens.output_tokens,
                tokens.total_tokens,
                tool,
                source,
                event.detail,
                event.failed,
                event.duration_ms
            ])?;
        }
    }
    savepoint.commit()
}

pub(crate) fn query(home: &Path, days: i64) -> Result<Value, String> {
    let days = if (1..=366).contains(&days) { days } else { 30 };
    summary(home, days, Timestamp::now(), TimeZone::system())
        .map_err(|error| format!("无法读取用量统计：{error}"))
}

#[derive(Default)]
struct Day {
    input: i64,
    output: i64,
    models: i64,
    tools: i64,
}

fn summary(
    home: &Path,
    days: i64,
    now: Timestamp,
    zone: TimeZone,
) -> Result<Value, Box<dyn std::error::Error>> {
    let today = now.to_zoned(zone.clone()).date();
    let start = today.checked_sub((days - 1).days())?;
    let since = start
        .to_datetime(Time::MIN)
        .to_zoned(zone.clone())?
        .timestamp()
        .as_millisecond();
    let dates = start.series(1.day()).take(days as usize);
    let mut daily = dates
        .map(|date| (date, Day::default()))
        .collect::<BTreeMap<_, _>>();
    let mut result = json!({"since":since,"firstAt":0,
        "totals":{"input":0,"output":0,"total":0,"modelCalls":0,"modelFailed":0,"toolCalls":0,"toolFailed":0,"sessions":0},
        "models":[],"tools":[],"skills":[],"sessions":[]
    });
    if let Some(mut connection) = open_read(home)? {
        let tx = connection.transaction()?;
        if has_table(&tx, "usage_events")? {
            fill_summary(&tx, since, &mut result)?;
            let mut statement =
                tx.prepare("SELECT at,kind,input,output FROM usage_events WHERE at>=?")?;
            let mut rows = statement.query([since])?;
            while let Some(row) = rows.next()? {
                let Ok(ts) = Timestamp::from_millisecond(row.get(0)?) else {
                    continue;
                };
                let Some(day) = daily.get_mut(&ts.to_zoned(zone.clone()).date()) else {
                    continue;
                };
                match row.get::<_, String>(1)?.as_str() {
                    "model" => {
                        day.models += 1;
                        day.input += row.get::<_, i64>(2)?;
                        day.output += row.get::<_, i64>(3)?;
                    }
                    "tool" => day.tools += 1,
                    _ => {}
                }
            }
        }
    }
    result["days"] = json!(daily.into_iter().map(|(date, day)| json!({
        "day":date.to_string(),"input":day.input,"output":day.output,"modelCalls":day.models,"toolCalls":day.tools
    })).collect::<Vec<_>>());
    Ok(result)
}

fn fill_summary(db: &Connection, since: i64, result: &mut Value) -> rusqlite::Result<()> {
    let first: i64 = db.query_row("SELECT COALESCE(MIN(at),0) FROM usage_events", [], |row| {
        row.get(0)
    })?;
    result["firstAt"] = json!(first);
    result["totals"] = db.query_row(
        "SELECT COALESCE(SUM(input) FILTER (WHERE kind='model'),0),
                COALESCE(SUM(output) FILTER (WHERE kind='model'),0),
                COALESCE(SUM(total) FILTER (WHERE kind='model'),0),
                COUNT(*) FILTER (WHERE kind='model'),
                COALESCE(SUM(failed) FILTER (WHERE kind='model'),0),
                COUNT(*) FILTER (WHERE kind='tool'),
                COALESCE(SUM(failed) FILTER (WHERE kind='tool'),0),
                COUNT(DISTINCT session_id)
         FROM usage_events WHERE at>=?",
        [since],
        |row| {
            Ok(
                json!({"input":number(row,0)?,"output":number(row,1)?,"total":number(row,2)?,
             "modelCalls":number(row,3)?,"modelFailed":number(row,4)?,"toolCalls":number(row,5)?,
             "toolFailed":number(row,6)?,"sessions":number(row,7)?}),
            )
        },
    )?;
    result["models"] = rows(db,
        "SELECT model,SUM(input),SUM(output),COUNT(*),SUM(failed) FROM usage_events
         WHERE kind='model' AND at>=? GROUP BY model ORDER BY SUM(total) DESC,COUNT(*) DESC,model LIMIT 20",
        since, |row| Ok(json!({"model":text(row,0)?,"input":number(row,1)?,"output":number(row,2)?,
            "calls":number(row,3)?,"failed":number(row,4)?})))?;
    result["tools"] = rows(db,
        "SELECT tool,source,COUNT(*),SUM(failed),CAST(AVG(duration_ms) AS INTEGER) FROM usage_events
         WHERE kind='tool' AND at>=? GROUP BY tool,source ORDER BY COUNT(*) DESC,tool,source LIMIT 40",
        since, |row| Ok(json!({"tool":text(row,0)?,"source":text(row,1)?,"calls":number(row,2)?,
            "failed":number(row,3)?,"avgMs":number(row,4)?})))?;
    result["skills"] = rows(db,
        "SELECT detail,COUNT(*) FROM usage_events WHERE kind='tool' AND tool='load_skill'
         AND detail!='' AND failed=0 AND at>=? GROUP BY detail ORDER BY COUNT(*) DESC,detail LIMIT 30",
         since, |row| Ok(json!({"skill":text(row,0)?,"uses":number(row,1)?})))?;
    result["sessions"] = rows(db,
        "SELECT u.session_id,COALESCE(s.title,''),SUM(u.total),COUNT(*) FROM usage_events u
         LEFT JOIN sessions s ON s.id=u.session_id WHERE u.kind='model' AND u.at>=? AND u.session_id!=''
         GROUP BY u.session_id ORDER BY SUM(u.total) DESC,u.session_id LIMIT 10",
        since, |row| Ok(json!({"sessionId":text(row,0)?,"title":text(row,1)?,"total":number(row,2)?,"calls":number(row,3)?})))?;
    Ok(())
}

fn rows(
    db: &Connection,
    query: &str,
    since: i64,
    row: impl FnMut(&Row<'_>) -> rusqlite::Result<Value>,
) -> rusqlite::Result<Value> {
    let mut statement = db.prepare(query)?;
    let rows = statement
        .query_map([since], row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(json!(rows))
}

fn text(row: &Row<'_>, index: usize) -> rusqlite::Result<String> {
    row.get(index)
}
fn number(row: &Row<'_>, index: usize) -> rusqlite::Result<i64> {
    row.get(index)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_usage_insert_keeps_the_outer_transaction_valid() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE usage_events(at INTEGER); CREATE TABLE messages(body TEXT);",
        )
        .unwrap();
        let mut tx = db.transaction().unwrap();
        tx.execute("INSERT INTO messages VALUES ('answer')", [])
            .unwrap();
        let event = Event {
            at: 0,
            operation: Operation::Model {
                name: "fixture".into(),
                tokens: Tokens::default(),
            },
            detail: String::new(),
            failed: false,
            duration_ms: 1,
        };
        assert!(append(&mut tx, "session", &[event]).is_err());
        tx.commit().unwrap();
        assert_eq!(
            db.query_row("SELECT body FROM messages", [], |row| row
                .get::<_, String>(0))
                .unwrap(),
            "answer"
        );
    }

    #[test]
    fn summarizes_legacy_rows_without_changing_them_and_uses_local_days() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("sessions.db");
        let zone = TimeZone::get("America/New_York").unwrap();
        let when = |source: &str| source.parse::<Timestamp>().unwrap();
        let now = when("2026-03-10T12:00:00Z");
        let empty = summary(home.path(), 3, now, zone.clone()).unwrap();
        assert!(!path.exists());
        assert_eq!(empty["days"].as_array().unwrap().len(), 3);
        assert_eq!(empty["firstAt"], 0);
        assert_eq!(
            empty["since"],
            when("2026-03-08T05:00:00Z").as_millisecond()
        );

        let mut db = Connection::open(&path).unwrap();
        db.execute_batch(
            "CREATE TABLE sessions (id TEXT PRIMARY KEY, title TEXT);
            INSERT INTO sessions VALUES ('s1','Original title');",
        )
        .unwrap();
        db.execute_batch(SCHEMA).unwrap();
        let insert = |at: &str, session, model, input, output, total, failed| {
            db.execute(
                "INSERT INTO usage_events(at,session_id,kind,model,input,output,total,failed) VALUES (?,?,'model',?,?,?,?,?)",
                params![when(at).as_millisecond(),session,model,input,output,total,failed],
            ).unwrap();
        };
        insert("2026-03-08T04:59:59Z", "old", "outside", 100, 10, 110, 0);
        insert("2026-03-09T03:59:59Z", "s1", "fixture", 15, 4, 19, 0);
        insert("2026-03-10T04:00:00Z", "deleted", "fixture", 5, 3, 8, 1);
        for (tool, source, detail, duration, failed) in [
            ("load_skill", "builtin", "Summary", 9, 0),
            ("load_skill", "builtin", "Unavailable", 13, 1),
            ("list", "mcp:Example", "", 18, 0),
        ] {
            db.execute(
                "INSERT INTO usage_events(at,session_id,kind,tool,source,detail,duration_ms,failed)
                 VALUES (?,'s1','tool',?,?,?,?,?)",
                params![
                    when("2026-03-10T08:00:00Z").as_millisecond(),
                    tool,
                    source,
                    detail,
                    duration,
                    failed
                ],
            )
            .unwrap();
        }
        let summary = summary(home.path(), 3, now, zone).unwrap();
        assert_eq!(
            summary["firstAt"],
            when("2026-03-08T04:59:59Z").as_millisecond()
        );
        assert_eq!(
            summary["totals"],
            json!({"input":20,"output":7,"total":27,
            "modelCalls":2,"modelFailed":1,"toolCalls":3,"toolFailed":1,"sessions":2})
        );
        assert_eq!(
            summary["days"],
            json!([
                {"day":"2026-03-08","input":15,"output":4,"modelCalls":1,"toolCalls":0},
                {"day":"2026-03-09","input":0,"output":0,"modelCalls":0,"toolCalls":0},
                {"day":"2026-03-10","input":5,"output":3,"modelCalls":1,"toolCalls":3}
            ])
        );
        assert_eq!(summary["tools"][0]["avgMs"], 11);
        assert_eq!(summary["tools"][1]["source"], "mcp:Example");
        assert_eq!(summary["skills"], json!([{"skill":"Summary","uses":1}]));
        assert_eq!(summary["sessions"][0]["title"], "Original title");
        assert_eq!(summary["sessions"][1]["title"], "");
        assert_eq!(
            db.query_row("SELECT COUNT(*) FROM usage_events", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            6
        );
        let mut tx = db.transaction().unwrap();
        append(
            &mut tx,
            "s1",
            &[Event {
                at: now.as_millisecond(),
                operation: Operation::Model {
                    name: "rust".into(),
                    tokens: Tokens {
                        input_tokens: 2,
                        output_tokens: 1,
                        total_tokens: 3,
                    },
                },
                detail: String::new(),
                failed: false,
                duration_ms: 1,
            }],
        )
        .unwrap();
        tx.commit().unwrap();
        let combined = super::summary(
            home.path(),
            3,
            now,
            TimeZone::get("America/New_York").unwrap(),
        )
        .unwrap();
        assert_eq!(combined["totals"]["total"], 30);
        assert_eq!(combined["totals"]["modelCalls"], 3);
        assert_eq!(combined["models"][1]["model"], "rust");
    }
}
