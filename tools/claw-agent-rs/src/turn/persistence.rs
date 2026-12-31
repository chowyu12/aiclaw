use super::*;

pub(super) fn remember_media_context(
    data_home: &Path,
    session: &str,
    user: &Value,
    field: &str,
    description: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(mut connection) = open_existing_for_write(data_home)? else {
        return Err("会话库不存在".into());
    };
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let checkpoint: String = tx.query_row(
        "SELECT messages FROM sessions WHERE id=?",
        [session],
        |row| row.get(0),
    )?;
    let checkpoint = crate::session_store::checkpoint::merge(&tx, session, checkpoint)?;
    let mut checkpoint: Vec<Value> = serde_json::from_str(&checkpoint)?;
    let message_id = user["ID"].as_str().ok_or("媒体消息 ID 缺失")?;
    let message = checkpoint
        .iter_mut()
        .find(|message| message["ID"] == message_id)
        .ok_or("媒体消息未保存")?;
    message[field] = json!(description);
    if tx.execute(
        "UPDATE transcript SET body=? WHERE session_id=? AND message_id=?",
        params![message.to_string(), session, message_id],
    )? != 1
    {
        return Err("找不到媒体消息历史".into());
    }
    tx.execute(
        "UPDATE sessions SET messages=? WHERE id=?",
        params![serde_json::to_string(&checkpoint)?, session],
    )?;
    tx.commit()?;
    Ok(())
}

pub(super) fn finish(
    data_home: &Path,
    session: &str,
    turn: &str,
    records: &[Value],
    state: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    finish_accounted(data_home, session, turn, records, state, &[])
}

pub(super) fn finish_accounted(
    data_home: &Path,
    session: &str,
    turn: &str,
    records: &[Value],
    state: Option<&str>,
    usage: &[usage::Event],
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(mut connection) = open_existing_for_write(data_home)? else {
        return Err("会话库不存在".into());
    };
    let mut tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    crate::session_store::checkpoint::append(&tx, session, records)?;
    if let Some(state) = state {
        crate::session_store::checkpoint::flush(&tx, session, Utc::now().timestamp_millis())?;
        tx.execute(
            "UPDATE submissions SET state=? WHERE session_id=? AND turn_id=? AND state='running'",
            params![state, session, turn],
        )?;
    }
    if let Err(error) = usage::append(&mut tx, session, usage) {
        eprintln!("Failed to persist usage: {error}");
    }
    tx.commit()?;
    Ok(())
}
