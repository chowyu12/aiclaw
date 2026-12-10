use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::LazyLock,
};

use regex::Regex;
use rusqlite::{Connection, params};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use url::Url;

pub(crate) mod thread;

type HistoryResult<T> = Result<T, Box<dyn std::error::Error>>;

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "PascalCase")]
struct Message {
    #[serde(rename = "ID")]
    id: String,
    #[serde(rename = "RequestID")]
    request_id: String,
    role: String,
    content: String,
    at: i64,
    images: Option<Vec<Value>>,
    shown: Option<Shown>,
    tool_calls: Option<Vec<ToolCall>>,
    #[serde(rename = "ToolCallID")]
    tool_call_id: String,
    #[serde(rename = "artifacts")]
    artifacts: Option<Vec<String>>,
    #[serde(rename = "sources")]
    sources: Option<Vec<Value>>,
    #[serde(rename = "outputContent")]
    output_content: Option<Vec<Value>>,
    #[serde(rename = "sampling")]
    sampling: Option<Value>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "PascalCase")]
struct Shown {
    hidden: bool,
    text: String,
    images: Option<Vec<Value>>,
    references: Option<Vec<thread::Reference>>,
}

#[derive(Deserialize)]
struct ToolCall {
    id: String,
    name: String,
    arguments: String,
}

pub fn stored_history(data_home: &Path, session_id: &str) -> HistoryResult<Option<Vec<Value>>> {
    let Some(mut connection) = crate::session_store::open_read(data_home)? else {
        return Ok(None);
    };
    let transaction = connection.transaction()?;
    let session = transaction.query_row(
        "SELECT config, messages FROM sessions WHERE id = ?",
        [session_id],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
    );
    let (config, checkpoint) = match session {
        Ok(session) => session,
        Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let config: Value = serde_json::from_str(&config)?;
    let messages = read_messages(&transaction, session_id, &checkpoint)?;
    let model = config["model"]["model"].as_str().unwrap_or("");
    let items = render_history(&messages, model);
    let items = if has_table(&transaction, "work_state")? {
        include_evidence(&transaction, session_id, items)?
    } else {
        items
    };
    Ok(Some(items))
}

pub(crate) fn read_messages<T: DeserializeOwned>(
    connection: &Connection,
    session_id: &str,
    checkpoint: &str,
) -> HistoryResult<Vec<T>> {
    let mut messages = Vec::new();
    if has_table(connection, "transcript")? {
        let mut statement = connection
            .prepare("SELECT body FROM transcript WHERE session_id = ? ORDER BY sequence")?;
        for row in statement.query_map([session_id], |row| row.get::<_, String>(0))? {
            messages.push(serde_json::from_str(&row?)?);
        }
    }
    if messages.is_empty() && !checkpoint.is_empty() {
        messages = serde_json::from_str::<Option<Vec<T>>>(checkpoint)?.unwrap_or_default();
    }
    Ok(messages)
}

pub(crate) fn has_table(connection: &Connection, name: &str) -> rusqlite::Result<bool> {
    connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = ?)",
        [name],
        |row| row.get(0),
    )
}

fn render_history(messages: &[Message], model: &str) -> Vec<Value> {
    let results: HashMap<_, _> = messages
        .iter()
        .filter(|message| message.role == "tool")
        .map(|message| (message.tool_call_id.as_str(), message))
        .collect();
    let mut items = Vec::new();
    let (mut seq, mut round) = (0, 0);
    for (index, message) in messages.iter().enumerate() {
        match message.role.as_str() {
            "user" => {
                let (text, images, refs) = match &message.shown {
                    Some(shown) if shown.hidden => continue,
                    Some(shown) => (&shown.text, &shown.images, &shown.references),
                    None if legacy_synthetic(&message.content) => continue,
                    None => (&message.content, &message.images, &None),
                };
                seq = 0;
                round = 0;
                items.push(item(json!({
                    "id": message_id(&message.id, "user", index), "kind": "userMessage",
                    "text": text, "at": message.at, "images": images, "references": refs,
                    "requestId": message.request_id
                })));
            }
            "assistant" => {
                seq += 1;
                round += 1;
                let calls = message.tool_calls.as_deref().unwrap_or(&[]);
                let sampling = if let Some(saved) =
                    message.sampling.as_ref().filter(|value| value.is_object())
                {
                    let mut saved = saved.clone();
                    seq = saved["seq"].as_i64().filter(|n| *n != 0).unwrap_or(seq);
                    round = saved["round"].as_i64().filter(|n| *n != 0).unwrap_or(round);
                    saved["seq"] = json!(seq);
                    saved["round"] = json!(round);
                    saved
                } else {
                    item(json!({
                        "id": format!("llm_h{index}"), "kind": "llm", "model": model,
                        "summary": model, "seq": seq, "round": round, "toolCalls": calls.len()
                    }))
                };
                items.push(sampling);
                if !message.content.trim().is_empty() {
                    items.push(item(json!({
                        "id": message_id(&message.id, "msg", index), "kind": "agentMessage",
                        "text": message.content, "at": message.at
                    })));
                }
                for (call_index, call) in calls.iter().enumerate() {
                    seq += 1;
                    items.push(tool_item(
                        call,
                        results.get(call.id.as_str()).copied(),
                        index * 1000 + call_index,
                        seq,
                    ));
                }
            }
            _ => {}
        }
    }
    items
}

pub(crate) fn message_id(id: &str, prefix: &str, index: usize) -> String {
    if id.is_empty() {
        format!("{prefix}_h{index}")
    } else {
        id.to_owned()
    }
}

pub(crate) fn legacy_synthetic(text: &str) -> bool {
    text == "（上一步截屏的画面）" || [
        "用户主动中断了上一轮。",
        "上一个模型已经开始处理这个任务，并留下了它的思考过程摘要。",
        "Another model already started working on this task and left a summary of its progress. Build on the work it has done and don't repeat what is already finished. Here is the summary it left:",
    ].iter().any(|prefix| text.starts_with(prefix))
}

// Only omit zero-valued fields of items constructed here. Persisted evidence can
// contain optional zero-duration measurements that must survive restoration.
fn item(mut value: Value) -> Value {
    value
        .as_object_mut()
        .expect("item is an object")
        .retain(|key, value| {
            key == "id"
                || key == "kind"
                || !(value.is_null()
                    || value == ""
                    || value == false
                    || value == 0
                    || value.as_array().is_some_and(Vec::is_empty))
        });
    value
}

fn tool_item(call: &ToolCall, result: Option<&Message>, index: usize, seq: i64) -> Value {
    let output = result.map_or("", |response| response.content.as_str());
    let saved = result.and_then(|response| response.sampling.as_ref());
    let approval = saved
        .and_then(|item| item["approvalOutcome"].as_str())
        .unwrap_or("");
    let failed = result.is_none() || output.starts_with("错误：") || output.starts_with("Error: ");
    item(json!({
        "id": saved.map_or_else(|| format!("tool_h{index}"), |item| item["id"].as_str().unwrap_or("").into()),
        "kind": "toolCall", "callId": call.id, "toolName": call.name, "toolArgs": call.arguments,
        "toolResult": if approval.is_empty() { output } else { saved.and_then(|item| item["toolResult"].as_str()).unwrap_or("") },
        "toolFailed": failed || !approval.is_empty(), "approvalOutcome": approval,
        "startedAt": saved.map(|item| &item["startedAt"]),
        "durationMs": saved.map(|item| &item["durationMs"]),
        "content": result.and_then(|response| response.output_content.as_ref()),
        "summary": saved.and_then(|item| item["title"].as_str()).map_or_else(|| tool_summary(call), str::to_owned), "seq": seq,
        "codeChildren": saved.and_then(|item| item.get("codeChildren")),
        "artifacts": artifacts(&call.name, output, result.and_then(|message| message.artifacts.as_deref())),
        "sources": sources(&call.name, output, result.and_then(|message| message.sources.as_deref())),
    }))
}

fn artifacts(tool: &str, output: &str, saved: Option<&[String]>) -> Vec<String> {
    static IMAGE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
        r"^(?:已生成并保存到 |Generated and saved to )(generated/image-[0-9]{8}-[0-9]{6}\.(?:png|jpg|jpeg|webp|gif))(?:（| \()[0-9]+ KB"
    ).expect("static image pattern")
    });
    if let Some(saved) = saved.filter(|paths| !paths.is_empty()) {
        return saved.to_vec();
    }
    if tool != "generate_image" && tool != "exec" {
        return Vec::new();
    }
    let mut seen = HashSet::new();
    output
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            let decoded = (tool == "exec")
                .then(|| serde_json::from_str::<String>(line).ok())
                .flatten();
            let capture = IMAGE.captures(decoded.as_deref().unwrap_or(line))?;
            let path = capture[1].to_owned();
            seen.insert(path.clone()).then_some(path)
        })
        .collect()
}

pub(crate) fn sources(tool: &str, output: &str, saved: Option<&[Value]>) -> Vec<Value> {
    if let Some(saved) = saved.filter(|items| !items.is_empty()) {
        return saved.to_vec();
    }
    let mut candidates = vec![output.to_owned()];
    if tool == "exec" {
        candidates.extend(
            output.lines().map(|line| {
                serde_json::from_str::<String>(line).unwrap_or_else(|_| line.to_owned())
            }),
        );
    } else if tool != "web_search" && !tool.ends_with("__web_search") {
        return Vec::new();
    }
    let mut seen = HashSet::new();
    let mut sources = Vec::new();
    for candidate in candidates {
        let Ok(response) = serde_json::from_str::<Value>(&candidate) else {
            continue;
        };
        if ["provider", "query"]
            .iter()
            .any(|key| response[*key].as_str().unwrap_or("").is_empty())
        {
            continue;
        }
        for hit in response["results"].as_array().into_iter().flatten() {
            let raw = hit["url"].as_str().unwrap_or("").trim();
            let Ok(url) = Url::parse(raw) else { continue };
            if !matches!(url.scheme(), "http" | "https")
                || !url.has_host()
                || !url.username().is_empty()
                || url.password().is_some()
                || raw
                    .split("://")
                    .nth(1)
                    .and_then(|rest| rest.split(['/', '?', '#']).next())
                    .is_some_and(|authority| authority.contains('@'))
            {
                continue;
            }
            let raw = raw.split('#').next().unwrap_or(raw);
            if seen.insert(raw.to_owned()) {
                sources.push(json!({
                    "title": hit["title"].as_str().unwrap_or("").trim(),
                    "url": raw,
                    "snippet": hit["snippet"].as_str().unwrap_or("").trim()
                }));
            }
        }
    }
    sources
}

fn tool_summary(call: &ToolCall) -> String {
    let Ok(args) = serde_json::from_str::<Value>(&call.arguments) else {
        return String::new();
    };
    let get = |key: &str| args[key].as_str().unwrap_or("");
    match call.name.as_str() {
        "run_command" => first_line(get("command"), 120),
        "read_file" | "write_file" | "edit_file" | "list_dir" | "read_office" | "write_docx"
        | "edit_docx" | "write_xlsx" | "write_pptx" => get("path").into(),
        "search_files" => get("pattern").into(),
        "ask_user" => format!("提问：{}", first_line(get("question"), 100)),
        "spawn_agent" => format!(
            "开子 agent {}：{}",
            get("task_name"),
            first_line(get("message"), 80)
        ),
        "send_message" | "followup_task" => {
            format!("→ {}：{}", get("target"), first_line(get("message"), 80))
        }
        "wait_agent" => "等子 agent 的结果".into(),
        "list_agents" => "看看子 agent 们在干什么".into(),
        "interrupt_agent" => format!("打断 {}", get("target")),
        "exec" => {
            let title = get("title").trim();
            if title.is_empty() {
                "运行代码脚本".into()
            } else {
                first_line(title, 100)
            }
        }
        _ => ["query", "keyword", "path", "name", "text", "q"]
            .iter()
            .map(|key| get(key))
            .find(|value| !value.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                first_line(
                    &args
                        .as_object()
                        .into_iter()
                        .flatten()
                        .map(|(key, value)| {
                            format!(
                                "{key}={}",
                                value
                                    .as_str()
                                    .map(str::to_owned)
                                    .unwrap_or_else(|| value.to_string())
                            )
                        })
                        .collect::<Vec<_>>()
                        .join(" "),
                    120,
                )
            }),
    }
}

fn first_line(text: &str, length: usize) -> String {
    let line = text.trim().split('\n').next().unwrap_or("");
    let mut chars = line.chars();
    let mut result: String = chars.by_ref().take(length).collect();
    if chars.next().is_some() {
        result.push('…');
    }
    result
}

fn include_evidence(
    connection: &Connection,
    session_id: &str,
    items: Vec<Value>,
) -> HistoryResult<Vec<Value>> {
    let mut query =
        connection.prepare("SELECT body FROM work_state WHERE session_id = ? AND kind = ?")?;
    let mut evidence = |kind: &str, anchor: &str| -> rusqlite::Result<Vec<Value>> {
        let key = format!("{kind}:{anchor}");
        let body = query.query_row(params![session_id, key], |row| row.get::<_, String>(0));
        match body {
            Ok(body) => Ok(serde_json::from_str::<Vec<Value>>(&body).unwrap_or_default()),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(Vec::new()),
            Err(error) => Err(error),
        }
    };
    let original_len = items.len();
    let mut timeline = Vec::with_capacity(original_len);
    for mut entry in items {
        let stored_children = entry
            .as_object_mut()
            .and_then(|item| item.remove("codeChildren"));
        let mut children = if let Some(Value::Array(children)) = stored_children {
            children
        } else if entry["toolName"] == "exec" {
            match entry["callId"].as_str().filter(|id| !id.is_empty()) {
                Some(id) => evidence("code-trace", id)?,
                None => Vec::new(),
            }
        } else {
            Vec::new()
        };
        children.retain(Value::is_object);
        for child in &mut children {
            child["parentId"] = entry["id"].clone();
        }
        timeline.push(entry);
        timeline.extend(children);
    }
    if timeline.len() > original_len {
        let mut seq = 0;
        for entry in &mut timeline {
            match entry["kind"].as_str() {
                Some("userMessage") => seq = 0,
                Some("toolCall" | "llm") => {
                    seq += 1;
                    entry["seq"] = json!(seq);
                }
                _ => {}
            }
        }
    }
    let mut anchors: HashMap<usize, Vec<&str>> = HashMap::new();
    let mut seen = HashSet::new();
    for (index, entry) in timeline.iter().enumerate() {
        let Some(id) = entry["id"].as_str().filter(|id| !id.is_empty()) else {
            continue;
        };
        seen.insert(id.to_owned());
        let children = timeline[index + 1..]
            .iter()
            .take_while(|child| child["parentId"] == id)
            .count();
        anchors.entry(index + children).or_default().push(id);
    }
    let mut result = Vec::with_capacity(timeline.len());
    for (index, entry) in timeline.iter().enumerate() {
        result.push(entry.clone());
        for anchor in anchors.get(&index).into_iter().flatten() {
            for phase in evidence("ui-phase", anchor)? {
                if let Some(id) = phase["id"].as_str()
                    && seen.insert(id.to_owned())
                {
                    result.push(phase);
                }
            }
        }
    }
    Ok(result)
}
