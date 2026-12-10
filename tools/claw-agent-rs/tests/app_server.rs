use std::{
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

use chrono::DateTime;
use rusqlite::Connection;
use serde_json::{Value, json};

fn exchange(data_home: &Path, input: &str) -> Vec<Value> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_aiclaw-app-server"))
        .arg("serve")
        .arg(format!("--data-home={}", data_home.display()))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{:?}", output.status);
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn timestamp_millis(value: &Value) -> i64 {
    DateTime::parse_from_rfc3339(value.as_str().unwrap())
        .unwrap()
        .timestamp_millis()
}

#[test]
fn session_catalog_reads_existing_databases_without_migrating_them() {
    let data_home = tempfile::tempdir().unwrap();
    let database = data_home.path().join("sessions.db");
    let input = concat!(
        "{\"id\":1,\"method\":\"session/list\"}\n",
        "{\"id\":2,\"method\":\"session/listArchived\"}\n",
        "{\"id\":3,\"method\":\"shutdown\"}\n",
    );
    let missing = exchange(data_home.path(), input);
    assert_eq!(missing[0]["result"]["sessions"], json!([]));
    assert!(!database.exists());

    let db = Connection::open(database).unwrap();
    db.execute_batch(
        "CREATE TABLE sessions (
           id TEXT, title TEXT, created_at INTEGER, updated_at INTEGER,
           workdir TEXT, model TEXT, turn_count INTEGER, config TEXT
         );
         INSERT INTO sessions VALUES
           ('parent', 'Original', 0, 1000, '/workspace', 'model', 1, '{}'),
           ('child', 'Follow-up', 0, 2500, '/workspace', 'model', 2, '{\"parentId\":\"parent\"}');",
    )
    .unwrap();
    let legacy = exchange(data_home.path(), input);
    let active = legacy[0]["result"]["sessions"].as_array().unwrap();
    assert_eq!(active.len(), 2);
    assert_eq!(active[0]["id"], "child");
    assert_eq!(active[0]["parentId"], "parent");
    assert_eq!(timestamp_millis(&active[0]["updatedAt"]), 2500);
    assert_eq!(legacy[1]["result"]["sessions"], json!([]));

    db.execute_batch(
        "ALTER TABLE sessions ADD COLUMN archived_at INTEGER NOT NULL DEFAULT 0;
         UPDATE sessions SET archived_at = 3000 WHERE id = 'child';",
    )
    .unwrap();
    let current = exchange(data_home.path(), input);
    assert_eq!(
        current[0]["result"]["sessions"].as_array().unwrap().len(),
        1
    );
    assert_eq!(current[0]["result"]["sessions"][0]["id"], "parent");
    assert_eq!(current[1]["result"]["sessions"][0]["id"], "child");
    assert_eq!(
        timestamp_millis(&current[1]["result"]["sessions"][0]["archivedAt"]),
        3000
    );
}

#[test]
fn line_protocol_reports_errors_and_stops_at_shutdown() {
    let data_home = tempfile::tempdir().unwrap();
    let responses = exchange(
        data_home.path(),
        concat!(
            "{\n",
            "[]\n",
            "{\"id\":\"host-1\",\"method\":\"initialize\"}\n",
            "{\"id\":1,\"method\":\"unknown\"}\n",
            "{\"method\":\"notification\"}\n",
            "{\"id\":2,\"method\":\"shutdown\"}\n",
            "{\"id\":3,\"method\":\"initialize\"}\n",
        ),
    );
    assert_eq!(responses.len(), 5);
    assert_eq!(responses[0]["error"]["code"], -32700);
    assert_eq!(responses[1]["error"]["code"], -32600);
    assert_eq!(responses[2]["id"], "host-1");
    assert_eq!(responses[2]["result"]["dataHome"], json!(data_home.path()));
    assert_eq!(responses[3]["error"]["code"], -32601);
    assert_eq!(responses[4]["result"], json!({}));
}

#[test]
fn session_mutations_preserve_legacy_data_and_commit_archive_as_one_operation() {
    let data_home = tempfile::tempdir().unwrap();
    let db = Connection::open(data_home.path().join("sessions.db")).unwrap();
    db.execute_batch(
        r#"CREATE TABLE sessions (
          id TEXT PRIMARY KEY, title TEXT, created_at INTEGER, updated_at INTEGER,
          workdir TEXT, model TEXT, turn_count INTEGER, config TEXT, messages TEXT
        );
        INSERT INTO sessions VALUES
          ('root', 'Original', 100, 500, '/project', 'model', 1, '{}', '[1]'),
          ('a', 'Child A', 200, 300, '/project', 'model', 2, '{"parentId":"root"}', '[]'),
          ('b', 'Child B', 300, 450, '/project', 'model', 1, '{"parentId":"root"}', '[]'),
          ('c', 'Grandchild', 400, 600, '/project', 'model', 0, '{"parentId":"b"}', '[]'),
          ('other', 'Another session', 200, 400, '/other', 'model', 0, '{}', '[]');"#,
    )
    .unwrap();
    let run = |method, params| {
        let request = json!({"id": 1, "method": method, "params": params});
        exchange(data_home.path(), &format!("{request}\n")).remove(0)
    };

    assert_eq!(
        run(
            "session/rename",
            json!({"sessionId":"root","title":" \n 新名称  "})
        )["result"],
        json!({"sessionId": "root", "title": "新名称"})
    );
    assert_eq!(
        run(
            "session/rename",
            json!({"sessionId":"root","title":"two\nlines"})
        )["error"]["code"],
        -32602
    );
    assert_eq!(
        run(
            "session/rename",
            json!({"sessionId":"unknown","title":"Missing"})
        )["error"]["code"],
        -32602
    );

    let stored = db
        .query_row(
            "SELECT title, manual_title, updated_at, messages FROM sessions WHERE id = 'root'",
            [],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(
        stored,
        ("新名称".into(), "新名称".into(), 500, "[1]".into())
    );

    let archive = json!({"sessionId":"root","archived":true});
    let order = json!(["c", "b", "a", "root"]);
    assert_eq!(
        run("session/archive", archive.clone())["result"]["sessions"],
        order
    );
    let remaining = run("session/list", json!({}));
    let remaining = remaining["result"]["sessions"].as_array().unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0]["id"], "other");
    assert_eq!(
        run(
            "session/archive",
            json!({"sessionId":"root","archived":false})
        )["result"]["sessions"],
        order
    );

    db.execute_batch(
        "CREATE TRIGGER reject_archive BEFORE UPDATE OF archived_at ON sessions
         WHEN NEW.id = 'b' BEGIN SELECT RAISE(ABORT, 'fixture conflict'); END;",
    )
    .unwrap();
    assert_eq!(run("session/archive", archive)["error"]["code"], -32603);
    assert_eq!(
        run("session/listArchived", json!({}))["result"]["sessions"],
        json!([])
    );
}
