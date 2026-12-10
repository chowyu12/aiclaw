use std::path::Path;

use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};

use crate::{
    goal,
    turn::{TurnError, submission_db},
};

pub(crate) fn snapshot(
    home: &Path,
    session: &str,
    active: Option<&str>,
    scheduled: &[&str],
) -> Result<Value, TurnError> {
    let db = submission_db(home)?;
    let mut statement = db.prepare(
        "SELECT request_id, turn_id, CASE state WHEN 'running' THEN 'uncertain' ELSE state END,
          COALESCE(json_extract(payload,'$.mode'),''), COALESCE(json_extract(payload,'$.text'),''), created_at
         FROM submissions WHERE session_id=?1 AND (state IN ('queued','uncertain')
           OR (state='running' AND (?2 IS NULL OR turn_id<>?2))) ORDER BY created_at, rowid",
    ).map_err(TurnError::internal)?;
    let mut pending = statement
        .query_map(params![session, active], |row| {
            Ok(
                json!({"requestId":row.get::<_, String>(0)?,"turnId":row.get::<_, String>(1)?,
            "state":row.get::<_, String>(2)?,"payload":{
                "mode":row.get::<_, String>(3)?,"text":row.get::<_, String>(4)?
            },"createdAt":row.get::<_, i64>(5)?}),
            )
        })
        .map_err(TurnError::internal)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(TurnError::internal)?;
    let (source, item): (String, String) = db.query_row(
        "SELECT COALESCE(json_extract(config,'$.forkSourceId'),''), COALESCE(json_extract(config,'$.forkItemId'),'')
         FROM sessions WHERE id=?",
        [session], |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional().map_err(TurnError::internal)?
     .ok_or_else(|| TurnError::invalid("会话不存在"))?;
    if pending.is_empty() {
        let execution = db.query_row(
            "SELECT COALESCE(json_extract(body,'$.turnId'),''),
             COALESCE(json_extract(body,'$.startedAt'),0)
             FROM work_state WHERE session_id=? AND kind='execution' AND json_extract(body,'$.state')='uncertain'",
            [session], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
        ).optional().map_err(TurnError::internal)?;
        if let Some((turn, at)) = execution {
            pending.push(json!({
                "requestId":"","turnId":turn,"state":"uncertain","createdAt":at,
                "payload":{"text":"上次执行意外中断，请核对当前结果。"}
            }));
        }
    }
    let goal = goal::read_from(&db, session)?;
    Ok(
        json!({"sessionId":session,"goal":goal,"forkSourceId":source,"forkItemId":item,
        "pending":pending,"queuedRequestIds":scheduled}),
    )
}

pub(crate) fn edit(home: &Path, session: &str, params: &Value) -> Result<Value, TurnError> {
    let request = request_id(params)?;
    let text = params["text"].as_str().ok_or_else(invalid_edit)?;
    let expected = params["expectedText"].as_str().ok_or_else(invalid_edit)?;
    let mut db = submission_db(home)?;
    let transaction = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(TurnError::internal)?;
    let (old_text, has_attachments): (String, bool) = transaction.query_row(
        "SELECT COALESCE(json_extract(payload,'$.text'),''),
           COALESCE(json_array_length(payload,'$.images'),0) + COALESCE(json_array_length(payload,'$.audioPaths'),0)
           + COALESCE(json_array_length(payload,'$.references'),0) > 0
         FROM submissions WHERE session_id=? AND request_id=? AND state='queued' AND json_extract(payload,'$.mode')='queue'",
        params![session, request], |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional().map_err(TurnError::internal)?
     .ok_or_else(|| TurnError::invalid("消息已离开队列，无法编辑"))?;
    if old_text != expected {
        return Err(TurnError::invalid("排队消息已被修改，请重新打开编辑"));
    }
    if text.trim().is_empty() && !has_attachments {
        return Err(TurnError::invalid("消息内容不能为空"));
    }
    transaction.execute(
        "UPDATE submissions SET payload=json_set(payload,'$.text',?) WHERE session_id=? AND request_id=?",
        params![text, session, request],
    ).map_err(TurnError::internal)?;
    transaction.commit().map_err(TurnError::internal)?;
    Ok(json!({"edited":true}))
}

pub(crate) fn dismiss(
    home: &Path,
    session: &str,
    request: &str,
    active: Option<&str>,
) -> Result<Value, TurnError> {
    let db = submission_db(home)?;
    let changed = db.execute(
        "UPDATE submissions SET state='dismissed' WHERE session_id=?1 AND request_id=?2
           AND (state IN ('queued','uncertain') OR (state='running' AND (?3 IS NULL OR turn_id<>?3)))",
        params![session, request, active],
    ).map_err(TurnError::internal)?;
    if changed == 0 {
        return Err(TurnError::invalid("消息正在运行、已经处理或不存在"));
    }
    Ok(json!({"dismissed":true}))
}

pub(crate) fn review_execution(home: &Path, session: &str, turn: &str) -> Result<Value, TurnError> {
    let changed = submission_db(home)?
        .execute(
            "UPDATE work_state SET body=json_set(body,'$.state','reviewed')
         WHERE session_id=?1 AND kind='execution' AND json_extract(body,'$.state')='uncertain'
         AND (?2='' OR json_extract(body,'$.turnId')=?2)",
            params![session, turn],
        )
        .map_err(TurnError::internal)?;
    if changed == 0 {
        return Err(TurnError::invalid("这次执行已无需恢复处理"));
    }
    Ok(json!({"dismissed":true}))
}

pub(crate) fn queued_turn(home: &Path, session: &str, request: &str) -> Result<String, TurnError> {
    submission_db(home)?.query_row(
        "SELECT turn_id FROM submissions WHERE session_id=? AND request_id=? AND state='queued' AND json_extract(payload,'$.mode')='queue'",
        params![session, request], |row| row.get(0),
    ).optional().map_err(TurnError::internal)?
     .ok_or_else(|| TurnError::invalid("消息已离开队列，无法引导"))
}

pub(crate) fn request_id(params: &Value) -> Result<&str, TurnError> {
    params["requestId"]
        .as_str()
        .filter(|id| !id.is_empty())
        .ok_or_else(|| TurnError::invalid("需要待处理消息的请求 ID"))
}

fn invalid_edit() -> TurnError {
    TurnError::invalid("缺少排队消息的编辑内容")
}
