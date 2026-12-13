use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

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
        "description": "Read retained output by output_id within this session. Follow nextOffset until hasMore=false. Offsets are UTF-8 byte offsets. complete=false indicates that only a prefix was retained. This never reruns the original action.",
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
    let db = open_existing_for_write(data_home)
        .map_err(|error| error.to_string())?
        .ok_or("会话数据库不可用")?;
    db.pragma_update(None, "foreign_keys", true)
        .map_err(|error| error.to_string())?;
    retain_in(&db, session, text, complete)
}

pub(crate) fn retain_in(
    db: &rusqlite::Connection, session: &str, text: &str, complete: bool,
) -> Result<(String, bool), String> {
    let boundary = text.floor_char_boundary(text.len().min(RETAINED_BYTES));
    let complete = complete && boundary == text.len();
    let value = RetainedOutput { text: (&text[..boundary]).into(), complete };
    let id = Uuid::new_v4().simple().to_string();
    let body = serde_json::to_string(&value).map_err(|error| error.to_string())?;
    db.execute(
        "INSERT INTO work_state(session_id,kind,body) VALUES(?,?,?)",
        (session, format!("tool-output:{id}"), body),
    )
    .map_err(|error| error.to_string())?;
    Ok((id, complete))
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
    let unavailable = "此会话中找不到该输出";
    let db = open_read(data_home)
        .map_err(|_| unavailable)?
        .ok_or(unavailable)?;
    let body: String = db
        .query_row(
            "SELECT body FROM work_state WHERE session_id=? AND kind=?",
            (session, format!("tool-output:{output_id}")),
            |row| row.get(0),
        )
        .map_err(|_| unavailable)?;
    let saved: RetainedOutput = serde_json::from_str(&body).map_err(|_| "无法读取已保留的输出")?;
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
) -> (String, Option<String>) {
    let boundary = text.floor_char_boundary(text.len().min(bytes));
    if complete && boundary == text.len() {
        return (text, None);
    }
    let data_home = data_home.to_owned();
    let session = session.to_owned();
    let mut preview = text[..boundary].to_owned();
    let retained =
        tokio::task::spawn_blocking(move || retain(&data_home, &session, &text, complete)).await;
    use std::fmt::Write as _;
    preview.push_str("\n[输出已截断]");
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
