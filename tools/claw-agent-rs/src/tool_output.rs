use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;
use sha2::{Digest, Sha256};

// Handles stay random and session-scoped. The internal digest covers both
// text and completeness and is never accepted from a model as a handle.
pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS tool_output_objects (digest TEXT PRIMARY KEY, body TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS tool_output_refs ON work_state(body)
 WHERE kind GLOB 'tool-output:*' AND body GLOB '{\"object\":*';
CREATE TRIGGER IF NOT EXISTS reclaim_output AFTER DELETE ON work_state
 WHEN OLD.kind GLOB 'tool-output:*' AND OLD.body GLOB '{\"object\":*'
BEGIN
 DELETE FROM tool_output_objects WHERE digest=json_extract(OLD.body,'$.object')
 AND NOT EXISTS (SELECT 1 FROM work_state WHERE kind GLOB 'tool-output:*'
 AND body GLOB '{\"object\":*' AND body=OLD.body);
END;";


use crate::session_store::{open_existing_for_write, open_read};

pub(crate) const RETAINED_BYTES: usize = 8 * 1024 * 1024;
pub(crate) const PREVIEW_BYTES: usize = 24 * 1024;
const PAGE_BYTES: usize = 4096;

#[derive(Deserialize, Serialize)]
struct RetainedOutput<'a> {
    text: std::borrow::Cow<'a, str>,
    complete: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Page {
    output_id: String,
    #[serde(default)]
    offset: usize,
    limit: Option<usize>,
}

pub(crate) fn definition() -> Value {
    json!({
        "name": "read_tool_output",
        "description": "Read saved session output without rerunning. Follow nextOffset (UTF-8 bytes) until hasMore=false. complete=false means prefix only.",
        "parameters": {"type":"object","properties":{
            "output_id":{"type":"string","minLength":32,"maxLength":32},
            "offset":{"type":"integer","minimum":0},
            "limit":{"type":"integer","minimum":1,"maximum":PAGE_BYTES}
        },"required":["output_id"],"additionalProperties":false}
    })
}

pub(crate) fn retain(
    data_home: &Path,
    session: &str,
    text: &str,
    complete: bool,
) -> Result<(String, bool), String> {
    let mut db = open_existing_for_write(data_home)
        .map_err(|error| error.to_string())?
        .ok_or("会话数据库不可用")?;
    db.pragma_update(None, "foreign_keys", true)
        .map_err(|error| error.to_string())?;
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    let result = retain_in(&tx, session, text, complete)?;
    tx.commit().map_err(|e| e.to_string())?;
    Ok(result)
}

pub(crate) fn retain_in(
    db: &rusqlite::Connection, session: &str, text: &str, complete: bool,
) -> Result<(String, bool), String> {
    let boundary = text.floor_char_boundary(text.len().min(RETAINED_BYTES));
    let complete = complete && boundary == text.len();
    let value = RetainedOutput { text: (&text[..boundary]).into(), complete };
    let id = Uuid::new_v4().simple().to_string();
    let body = serde_json::to_string(&value).map_err(|error| error.to_string())?;
    let body = if crate::history::has_table(db,"tool_output_objects").map_err(|e|e.to_string())? {
        let digest = Sha256::digest(body.as_bytes()).iter().map(|b| format!("{b:02x}")).collect::<String>();
        db.execute("INSERT INTO tool_output_objects VALUES(?,?) ON CONFLICT(digest) DO NOTHING",
            (&digest, &body)).map_err(|e| e.to_string())?;
        json!({"object":digest}).to_string()
    } else {body};
    db.execute(
        "INSERT INTO work_state(session_id,kind,body) VALUES(?,?,?)",
        (session, format!("tool-output:{id}"), body),
    )
    .map_err(|error| error.to_string())?;
    Ok((id, complete))
}

// Copy only bodies referenced by the selected transcript, in the transaction
// that creates the destination. Handles remain scoped to their session.
pub(crate) fn inherit(
    db: &rusqlite::Transaction<'_>,
    source: &str,
    target: &str,
    messages: &[Value],
) -> rusqlite::Result<()> {
    let mut ids = std::collections::HashSet::new();
    let mut add = |value: &Value| {
        if let Some(id) = value
            .as_str()
            .filter(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            ids.insert(id.to_owned());
        }
    };
    for message in messages {
        for reference in message["contextRefs"].as_array().into_iter().flatten() {
            add(&reference["output_id"]);
        }
        if message["Role"] != "tool" {
            continue;
        }
        add(&message["contextOutputId"]);
        let text = message["Content"].as_str().unwrap_or_default();
        if let Some(saved) = message["retainedOutputs"].as_array() {
            for id in saved {
                add(id);
            }
        } else {
            // Legacy previews have no structured metadata. Recognize only host
            // markers, never arbitrary output_id strings in user/model text.
            for line in text.lines() {
                if let Some(rest) = line.strip_prefix("Partial output: output_id=")
                    && line.ends_with("then follow nextOffset.")
                    && let Some((id, _)) = rest.split_once("; retained_complete=")
                {
                    add(&json!(id));
                }
                if line.starts_with("Retained ")
                    && line.ends_with("Use read_tool_output to recover omitted content.")
                    && let Some((_, rest)) = line.split_once(" output: output_id=")
                    && let Some((id, _)) = rest.split_once(". ")
                {
                    add(&json!(id));
                }
            }
        }
        if message["sampling"]["toolName"] == "context_archive"
            && let Ok(result) = serde_json::from_str::<Value>(text)
        {
            add(&result["output_id"]);
            for reference in result["saved"].as_array().into_iter().flatten() {
                add(&reference["output_id"]);
            }
        }
    }
    let mut copy = db.prepare(
        "INSERT INTO work_state(session_id,kind,body)
        SELECT ?1,kind,body FROM work_state WHERE session_id=?2 AND kind=?3",
    )?;
    for id in ids {
        copy.execute((target, source, format!("tool-output:{id}")))?;
    }
    Ok(())
}

fn load(data_home: &Path, session: &str, output_id: &str) -> Result<RetainedOutput<'static>, String> {
    let unavailable = "此会话中找不到该输出";
    let db = open_read(data_home)
        .map_err(|_| unavailable)?
        .ok_or(unavailable)?;
    let query = if crate::history::has_table(&db, "tool_output_objects").map_err(|_| unavailable)? {
        "SELECT COALESCE(o.body,w.body) FROM work_state w LEFT JOIN tool_output_objects o
         ON o.digest=json_extract(w.body,'$.object') WHERE w.session_id=? AND w.kind=?"
    } else {
        "SELECT body FROM work_state WHERE session_id=? AND kind=?"
    };
    let body: String = db
        .query_row(
            query,
            (session, format!("tool-output:{output_id}")),
            |row| row.get(0),
        )
        .map_err(|_| unavailable)?;
    let saved: RetainedOutput = serde_json::from_str(&body).map_err(|_| "无法读取已保留的输出")?;
    Ok(saved)
}

pub(crate) fn complete_text(home: &Path, session: &str, id: &str) -> Option<String> {
    let saved = load(home, session, id).ok()?;
    saved.complete.then(||saved.text.into_owned())
}

pub(crate) fn read(data_home: &Path, session: &str, arguments: &str) -> Result<String, String> {
    let Page {
        output_id,
        offset,
        limit,
    } = serde_json::from_str(arguments).map_err(|_| "无效的输出分页参数")?;
    if output_id.len() != 32 || !output_id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("无效的 output_id".into());
    }
    let limit = limit.unwrap_or(PAGE_BYTES);
    if !(1..=PAGE_BYTES).contains(&limit) {
        return Err(format!("limit 必须在 1 到 {PAGE_BYTES} 之间"));
    }
    let saved = load(data_home, session, &output_id)?;
    if !saved.text.is_char_boundary(offset) {
        return Err("offset 必须指向已保留输出中的 UTF-8 字符边界".into());
    }
    let end = saved
        .text
        .floor_char_boundary((offset + limit).min(saved.text.len()));
    if end == offset && offset < saved.text.len() {
        return Err("limit 小于下一个 UTF-8 字符占用的字节数".into());
    }
    Ok(json!({
        "text":&saved.text[offset..end], "offset":offset, "nextOffset":end,
        "totalBytes":saved.text.len(), "hasMore":end < saved.text.len(), "complete":saved.complete
    })
    .to_string())
}

pub(crate) async fn preview(
    data_home: &Path,
    session: &str,
    text: String,
    bytes: usize,
    complete: bool,
    include_tail: bool,
) -> (String, Option<String>) {
    let boundary = text.floor_char_boundary(text.len().min(bytes));
    if complete && boundary == text.len() {
        return (text, None);
    }
    let data_home = data_home.to_owned();
    let session = session.to_owned();
    // For commands the final diagnostic often matters most. A partial capture
    // has no reliable end, and structured/code results keep prefix semantics.
    let mut preview = if complete && include_tail {
        let head = text.floor_char_boundary(bytes / 2);
        let tail = text.ceil_char_boundary(text.len() - bytes / 2);
        format!("{}\n[输出已截断]\n{}", &text[..head], &text[tail..])
    } else {
        format!("{}\n[输出已截断]", &text[..boundary])
    };
    let retained =
        tokio::task::spawn_blocking(move || retain(&data_home, &session, &text, complete)).await;
    use std::fmt::Write as _;
    if let Ok(Ok((id, complete))) = retained {
        let _ = write!(
            preview,
            "\nPartial output: output_id={id}; retained_complete={complete}. Use read_tool_output with this output_id and offset=0, then follow nextOffset."
        );
        (preview, Some(id))
    } else {
        preview
            .push_str("\nFull output could not be saved. Do not treat this preview as complete.");
        (preview, None)
    }
}

pub(crate) async fn preserve_code_result(
    data_home: &Path,
    session: &str,
    text: String,
) -> (String, Option<String>) {
    let data_home = data_home.to_owned();
    let session = session.to_owned();
    tokio::task::spawn_blocking(move || {
        let retained = retain(&data_home, &session, &text, true)
            .ok()
            .map(|(id, _)| id);
        (text, retained)
    })
    .await
    .unwrap_or_else(|_| ("Unable to retain the Code Mode tool result.".into(), None))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn command_preview_keeps_diagnostics_and_recoverable_middle() {
        let home = tempfile::tempdir().unwrap();
        let db = rusqlite::Connection::open(home.path().join("sessions.db")).unwrap();
        db.execute_batch("CREATE TABLE work_state(session_id TEXT, kind TEXT, body TEXT);")
            .unwrap();
        let text = "start中文中间中文end";
        let (sample, id) = preview(home.path(), "s", text.into(), 12, true, true).await;
        assert!(sample.starts_with("start\n[输出已截断]"));
        assert!(sample.contains("文end") && !sample.contains("中间"));
        let page = read(home.path(), "s", &json!({"output_id":id.unwrap()}).to_string()).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&page).unwrap()["text"], text);
        let (partial, _) = preview(home.path(), "s", text.into(), 12, false, true).await;
        assert!(!partial.contains("文end"));
        assert!(partial.contains("retained_complete=false"));
    }

    #[test]
    fn reads_legacy_rows_and_does_not_expose_them_to_other_sessions() {
        let home = tempfile::tempdir().unwrap();
        let db = rusqlite::Connection::open(home.path().join("sessions.db")).unwrap();
        db.execute_batch("CREATE TABLE work_state(session_id TEXT, kind TEXT, body TEXT);")
            .unwrap();
        let id = "0123456789abcdef0123456789abcdef";
        db.execute(
            "INSERT INTO work_state VALUES(?,?,?)",
            (
                "old-session",
                format!("tool-output:{id}"),
                r#"{"text":"天气","complete":false}"#,
            ),
        )
        .unwrap();
        let read_page = |session, offset, limit| {
            read(
                home.path(),
                session,
                &json!({"output_id":id,"offset":offset,"limit":limit}).to_string(),
            )
        };
        let first: Value = serde_json::from_str(&read_page("old-session", 0, 4).unwrap()).unwrap();
        assert_eq!(
            first,
            json!({
                "text":"天", "offset":0, "nextOffset":3, "totalBytes":6, "hasMore":true, "complete":false
            })
        );
        assert!(read_page("other-session", 0, 4).is_err());
        assert!(read_page("old-session", 1, 4).is_err());
        assert!(read_page("old-session", 0, 2).is_err());
        assert!(read_page("old-session", 0, 4097).is_err());
        let text = "文".repeat(RETAINED_BYTES / 3 + 1);
        let (id, complete) = retain(home.path(), "old-session", &text, true).unwrap();
        assert!(!complete);
        let tail: Value = serde_json::from_str(
            &read(
                home.path(),
                "old-session",
                &json!({"output_id":id,"offset":RETAINED_BYTES / 3 * 3 - 3}).to_string(),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(tail["text"], "文");
        assert_eq!(tail["complete"], false);
        assert_eq!(tail["hasMore"], false);
    }
}

#[cfg(test)]
mod inheritance_tests {
    use super::*;
    #[test]
    fn legacy_forks_only_inherit_local_output_markers_and_rollback_with_session() {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE work_state(session_id TEXT, kind TEXT, body TEXT,PRIMARY KEY(session_id,kind));").unwrap();
        let save = |owner| retain_in(&db, owner, "payload", true).unwrap().0;
        let own = save("source");
        let ignored = save("source");
        let foreign = save("different");
        let marker = |id: &str| {
            format!(
                "...\n[输出已截断]\nPartial output: output_id={id}; retained_complete=true. Use read_tool_output with this output_id and offset=0, then follow nextOffset."
            )
        };
        let messages = [
            json!({"Role":"tool","Content":marker(&own)}),
            json!({"Role":"tool","Content":format!("arbitrary output_id={ignored}")}),
            json!({"Role":"user","Content":marker(&ignored)}),
            json!({"Role":"tool","retainedOutputs":[foreign]}),
        ];
        let tx = db.transaction().unwrap();
        inherit(&tx, "source", "fork", &messages).unwrap();
        let query = "SELECT kind FROM work_state WHERE session_id='fork'";
        let copied = tx
            .prepare(query)
            .unwrap()
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(copied, [format!("tool-output:{own}")]);
        tx.rollback().unwrap();
        assert!(!db.prepare(query).unwrap().exists([]).unwrap());
    }
}
