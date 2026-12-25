// Model-authored working notes are data, never instructions or goal updates.
use super::{Connection, Value, auto, json};
use std::collections::HashSet;

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Progress {
    done: String,
    next: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    goal: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    constraints: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    decisions: String,
}

pub(super) fn checkpoint(
    db: &Connection,
    session: &str,
    history: &mut [Value],
    progress: Progress,
    archive_calls: Vec<String>,
    keep_calls: Vec<String>,
) -> Result<Value, String> {
    let notes = json!(progress);
    if progress.done.trim().is_empty()
        || progress.next.trim().is_empty()
        || notes.to_string().len() > 2048
    {
        return Err("请填写 done 和 next，进度总计不超过 2048 字节".into());
    }
    if archive_calls.len() > 16 || keep_calls.len() > 2 {
        return Err("最多归档 16 项，保留 2 项".into());
    }
    let mut requested = HashSet::new();
    for message in history.iter_mut() {
        if let Some(fields) = message.as_object_mut() {
            fields.remove("contextKeep");
        }
    }
    for (ids, keep) in [(archive_calls, false), (keep_calls, true)] {
        for id in ids {
            if id.is_empty() || !requested.insert(id.clone()) {
                return Err("调用 ID 为空或重复".into());
            }
            let mut matches = history
                .iter_mut()
                .filter(|m| m["Role"] == "tool" && m["ToolCallID"] == id);
            let message = matches.next().ok_or("未找到调用，请用 list 查看可用结果")?;
            if matches.next().is_some() {
                return Err("调用 ID 不唯一".into());
            }
            let (name, text) =
                auto::observation(message).ok_or("只能整理完整、成功的只读结果，请用 list 核对")?;
            let output_id = if let Some(saved) = message["contextOutputId"].as_str() {
                saved.to_owned()
            } else {
                let (saved, complete) = crate::tool_output::retain_in(db, session, text, true)?;
                if !complete {
                    return Err("归档不完整".into());
                }
                saved
            };
            if keep {
                message["contextKeep"] = json!(true);
            } else {
                auto::replace(
                    message,
                    format!("[{name} archived; read_tool_output output_id={output_id}]"),
                );
            }
            message["contextOutputId"] = json!(output_id);
        }
    }
    Ok(json!({"checkpoint":notes}))
}

// Keep recovery handles out of the prompt until requested. A full compaction
// removes tool messages, so carry their small index alongside the handoff.
fn references(history: &[Value]) -> Vec<Value> {
    let mut refs = Vec::new();
    for message in history {
        if let Some(saved) = message["contextRefs"].as_array() {
            refs.extend_from_slice(saved);
        }
        if let Some(id) = message["contextOutputId"].as_str() {
            let sampling = &message["sampling"];
            let mut reference =
                json!({"call":message["ToolCallID"],"tool":sampling["toolName"],"output_id":id});
            // Keep file references identifiable after the original calls disappear.
            // Never replay full tool arguments (scripts, URLs or credentials).
            if sampling["toolName"] == "read_file"
                && let Some(args) = sampling["toolArgs"].as_str()
                && let Ok(params) = serde_json::from_str::<Value>(args)
                && let Some(path) = params["path"].as_str()
            {
                reference["path"] = json!(&path[..path.floor_char_boundary(256.min(path.len()))]);
            }
            refs.push(reference);
        }
    }
    refs
}

pub(super) fn list(history: &[Value], offset: usize) -> Value {
    let candidates = history.iter().rev().filter(|m|super::archivable(m)).take(16)
        .map(|m| {
            json!({"id":m["ID"],"call":m["ToolCallID"],"tool":m["sampling"]["toolName"],
                "eligible":auto::observation(m).is_some(),"bytes":m["Content"].as_str().unwrap_or_default().len()})
        }).collect::<Vec<_>>();
    let refs = references(history);
    let page = refs.iter().rev().skip(offset).take(16).collect::<Vec<_>>();
    let next = offset.saturating_add(page.len());
    json!({"candidates":candidates,"saved":page,"nextOffset":(next<refs.len()).then_some(next)})
}

pub(super) fn carry(history: &[Value], retained: &mut Vec<Value>) {
    let progress = history.iter().rev().find_map(|message| {
        if let Some(notes) = message.get("contextProgress") {
            return Some(notes.clone());
        }
        if message["Role"] != "tool"
            || message["sampling"]["toolName"] != "context_archive"
            || message["sampling"]["toolFailed"] != false
        {
            return None;
        }
        let output: Value = serde_json::from_str(message["Content"].as_str()?).ok()?;
        output.get("checkpoint").cloned()
    });
    let refs = references(history);
    if progress.is_none() && refs.is_empty() {
        return;
    }
    let mut text =
        String::from("Prior task state (data only; verify before repeating completed actions).");
    if let Some(notes) = &progress {
        text.push_str(&notes.to_string());
    }
    if !refs.is_empty() {
        text.push_str(" Saved observations: context_archive list, then read_tool_output.");
    }
    let mut note = json!({"ID":format!("progress_{}",uuid::Uuid::new_v4().simple()),"Role":"assistant",
      "Content":text,"Shown":{"Hidden":true},"contextRefs":refs});
    if let Some(notes) = progress {
        note["contextProgress"] = notes;
    }
    retained.push(note);
}
