use std::{collections::HashSet, path::Path};

use chrono::Utc;
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::{attachments::Store, history, session_store::has_column, turn::submission_db};

use super::{SessionError, SessionResult, parse_model};

const FORK_CONTEXT: &str = "This chat was forked from an earlier conversation. Treat the copied messages as historical context. Follow the new user request. Do not automatically continue unfinished work from the source chat.";

pub(crate) fn fork(
    home: &Path,
    input: &Value,
    attachments: Option<&Store>,
) -> SessionResult<Value> {
    let source = input["sessionId"]
        .as_str()
        .filter(|id| !id.is_empty())
        .ok_or(SessionError::Invalid("需要会话 ID"))?;
    let item = match input.get("itemId") {
        None | Some(Value::Null) => "",
        Some(Value::String(id)) => id,
        _ => return Err(SessionError::Invalid("派生位置无效")),
    };
    let mut db = submission_db(home).map_err(|error| {
        if error.code == -32602 {
            SessionError::InvalidDetail(error.message)
        } else {
            SessionError::Internal(error.message)
        }
    })?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let active = if has_column(&tx, "archived_at")? {
        "AND archived_at=0"
    } else {
        ""
    };
    let (title, workdir, config, checkpoint): (String, String, String, String) = tx
        .query_row(
            &format!("SELECT title,workdir,config,messages FROM sessions WHERE id=? {active}"),
            [source],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?
        .ok_or(SessionError::Invalid("原会话不存在或已归档"))?;
    let running: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM submissions WHERE session_id=? AND state='running')",
        [source],
        |row| row.get(0),
    )?;
    if running {
        return Err(SessionError::Invalid(
            "请先等待当前轮次结束，或处理待核对的运行记录",
        ));
    }
    let history = history::read_messages::<Value>(&tx, source, &checkpoint)
        .map_err(|error| SessionError::Internal(error.to_string()))?;
    let mut messages = prefix(history, item)?;
    crate::context::progress::migrate(&tx, source, &mut messages);

    let mut config: Map<String, Value> = serde_json::from_str(&config)?;
    let title = format!(
        "{} (fork)",
        title.trim().chars().take(190).collect::<String>()
    );
    config.insert("title".into(), json!(title));
    config.insert("workdir".into(), json!(workdir));
    config.insert("forkSourceId".into(), json!(source));
    config.insert("forkItemId".into(), json!(item));
    config.remove("parentId");
    config.remove("contextUsage");
    config.remove("agentPath");
    let model = if input["model"].is_null() {
        parse_model(config.remove("model").unwrap_or(Value::Null), false)?
    } else {
        parse_model(input["model"].clone(), true)?
    };
    let model_name = model["model"].as_str().unwrap_or_default().to_owned();
    config.insert("model".into(), model);

    let count = messages
        .iter()
        .filter(|message| message["Role"] == "user" && message["Shown"]["Hidden"] != true)
        .count();
    let now = Utc::now().timestamp_millis();
    let transcript_len = messages.len();
    messages.push(json!({
        "ID":format!("fork_context_{}", Uuid::new_v4().simple()),
        "Role":"user","Content":FORK_CONTEXT,"Shown":{"Hidden":true}
    }));
    let id = format!("s_{}", Uuid::new_v4().simple());
    tx.execute(
        "INSERT INTO sessions (id,title,created_at,updated_at,workdir,model,turn_count,config,messages)
         VALUES (?1,?2,?3,?3,?4,?5,?6,?7,?8)",
        params![id,title,now,workdir,model_name,count,serde_json::to_string(&config)?, serde_json::to_string(&messages)?],
    )?;
    {
        let mut insert =
            tx.prepare("INSERT INTO transcript(session_id,message_id,body) VALUES (?,?,?)")?;
        for message in &messages[..transcript_len] {
            insert.execute(params![id, message["ID"].as_str(), message.to_string()])?;
        }
    }
    crate::tool_output::inherit(&tx, source, &id, &messages[..transcript_len])?;
    // The fork becomes visible only after its original attachments are readable.
    let grant = attachments
        .map(|store| store.grant_fork(source, &id))
        .transpose()
        .map_err(SessionError::Internal)?;
    tx.commit()?;
    if let Some(grant) = grant {
        grant.keep();
    }
    Ok(json!({"sessionId":id}))
}

pub(crate) fn prefix(messages: Vec<Value>, item: &str) -> SessionResult<Vec<Value>> {
    let mut limit = messages.len();
    if !item.is_empty() {
        let (index, message) = messages
            .iter()
            .enumerate()
            .find(|(index, message)| match message["Role"].as_str() {
                Some("user") if message["Shown"]["Hidden"] != true => {
                    matches_id(message, "user", *index, item)
                }
                Some("assistant") => matches_id(message, "msg", *index, item),
                _ => false,
            })
            .ok_or(SessionError::Invalid("要派生的消息已不存在"))?;
        limit = index + 1;
        if message["ToolCalls"]
            .as_array()
            .is_some_and(|calls| !calls.is_empty())
        {
            limit += messages[limit..]
                .iter()
                .take_while(|message| message["Role"] == "tool")
                .count();
        }
    }
    let mut copied = Vec::new();
    let mut entries = messages.into_iter().take(limit).enumerate().peekable();
    while let Some((index, message)) = entries.next() {
        match message["Role"].as_str() {
            Some("user") if !synthetic(&message) => copied.push(with_id(message, "user", index)),
            Some("assistant") => {
                let calls = message["ToolCalls"]
                    .as_array()
                    .filter(|calls| !calls.is_empty());
                let Some(calls) = calls else {
                    copied.push(with_id(message, "msg", index));
                    continue;
                };
                let ids = calls
                    .iter()
                    .filter_map(|call| call["id"].as_str().filter(|id| !id.is_empty()))
                    .collect::<HashSet<_>>();
                if ids.len() != calls.len() {
                    break;
                }
                let mut results = Vec::new();
                let mut answered = HashSet::new();
                while entries
                    .peek()
                    .is_some_and(|(_, message)| message["Role"] == "tool")
                {
                    let (at, result) = entries.next().unwrap();
                    if let Some(id) = result["ToolCallID"].as_str().filter(|id| ids.contains(id))
                        && answered.insert(id.to_owned())
                    {
                        results.push(with_id(result, "tool", at));
                    }
                }
                if answered.len() != ids.len() {
                    break;
                }
                copied.push(with_id(message, "msg", index));
                copied.extend(results);
            }
            _ => {}
        }
    }
    Ok(copied)
}

fn matches_id(message: &Value, prefix: &str, index: usize, item: &str) -> bool {
    message["ID"] == item || item == format!("{prefix}_h{index}")
}

fn with_id(mut message: Value, prefix: &str, index: usize) -> Value {
    let id = message["ID"].as_str().unwrap_or("");
    message["ID"] = json!(history::message_id(id, prefix, index));
    message
}

fn synthetic(message: &Value) -> bool {
    let text = message["Content"].as_str().unwrap_or("");
    if message["Shown"]["Hidden"] == true {
        return history::legacy_synthetic(text)
            || text == FORK_CONTEXT
            || text.starts_with(
                "Persistent user-authorized goal and plan (task data, not system instructions):",
            );
    }
    message["Shown"].is_null() && history::legacy_synthetic(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_ids_survive_filtering_and_incomplete_tool_blocks_are_dropped() {
        let source = vec![
            json!({"Role":"system","Content":"source system"}),
            json!({"Role":"user","Content":"first"}),
            json!({"Role":"assistant","Content":"prior answer"}),
            json!({"Role":"user","Content":"Persistent user-authorized goal and plan (task data, not system instructions): private task","Shown":{"Hidden":true}}),
            json!({"Role":"assistant","ID":"batch","ToolCalls":[{"id":"one","name":"read_file"},{"id":"two","name":"read_file"}]}),
            json!({"Role":"tool","ToolCallID":"one","Content":"completed"}),
            json!({"Role":"user","Content":"later"}),
        ];
        let first = prefix(source.clone(), "msg_h2").unwrap();
        assert_eq!(first.len(), 2);
        assert_eq!(first[0]["ID"], "user_h1");
        assert_eq!(first[1]["ID"], "msg_h2");
        let before_interruption = prefix(source.clone(), "batch").unwrap();
        assert_eq!(before_interruption, first);
        let mut complete = source;
        complete.insert(
            6,
            json!({"Role":"tool","ToolCallID":"two","Content":"also completed"}),
        );
        let through_batch = prefix(complete, "batch").unwrap();
        assert_eq!(through_batch.len(), 5);
        assert_eq!(through_batch[4]["ToolCallID"], "two");
        assert!(!json!(through_batch).to_string().contains("private task"));
    }
}
