use crate::{
    call,
    options::Options,
    terminal::{Console, Input, safe},
};
use aiclaw_app_server::runtime::Runtime;
use serde_json::{Value, json};
use std::path::Path;

const LINK: &str = "aiclaw://sessions/";

pub fn id(target: &str) -> Result<&str, String> {
    let id = target.strip_prefix(LINK).unwrap_or(target);
    if id.is_empty()
        || id.len() > 128
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return Err("invalid AIClaw session ID or link".into());
    }
    Ok(id)
}

fn list(runtime: &Runtime, archived: bool) -> Result<Vec<Value>, String> {
    let mut rows = call(runtime, "session/list", json!({}))?["sessions"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    if archived {
        rows.extend(
            call(runtime, "session/listArchived", json!({}))?["sessions"]
                .as_array()
                .cloned()
                .unwrap_or_default(),
        );
    }
    Ok(rows)
}

pub fn latest(runtime: &Runtime, cwd: &Path) -> Result<String, String> {
    for row in list(runtime, false)? {
        if field(&row, "parentId").is_empty()
            && std::fs::canonicalize(field(&row, "workdir")).is_ok_and(|path| path == cwd)
        {
            return Ok(field(&row, "id").into());
        }
    }
    Err("no CLI session found for this directory".into())
}

pub async fn transcript(
    runtime: &Runtime,
    target: &str,
    links: bool,
    console: &Console,
) -> Result<(), String> {
    let session = id(target)?;
    let result = call(runtime, "session/history", json!({"sessionId":session}))?;
    let items = result["items"].as_array().into_iter().flatten();
    for item in items.clone() {
        let speaker = match field(item, "kind") {
            "userMessage" => "You",
            "agentMessage" => "AIClaw",
            _ => continue,
        };
        console
            .write(false, format!("{speaker}: {}\n", safe(field(item, "text"))))
            .await?;
    }
    if !links {
        return Ok(());
    }
    let rows = list(runtime, true)?;
    let mut seen = std::collections::HashSet::from([session.to_owned()]);
    let mut related = Vec::new();
    if let Some(source) = rows.iter().find(|row| row["id"] == session) {
        related.push(("Parent session".into(), field(source, "parentId")));
    }
    for row in rows.iter().filter(|row| row["parentId"] == session) {
        related.push((
            format!("Child agent {}", safe(field(row, "title"))),
            field(row, "id"),
        ));
    }
    for item in items {
        for reference in item["references"].as_array().into_iter().flatten() {
            related.push((
                format!("Referenced session {}", safe(field(reference, "title"))),
                field(reference, "id"),
            ));
        }
    }
    for (label, target) in related {
        if id(target).is_ok_and(|value| value == target) && seen.insert(target.into()) {
            console
                .write(false, format!("{label}: {LINK}{target}\n"))
                .await?;
        }
    }
    Ok(())
}

pub async fn run(
    runtime: &Runtime,
    options: &Options,
    console: &Console,
    input: &Input,
) -> Result<(), String> {
    let args = options.args.iter().map(String::as_str).collect::<Vec<_>>();
    let query = match args.as_slice() {
        ["show", target] if !options.open => {
            return transcript(runtime, target, false, console).await;
        }
        ["open", target] if !options.open => {
            return transcript(runtime, target, true, console).await;
        }
        ["list"] if !options.open => String::new(),
        ["search", words @ ..] if !words.is_empty() => words.join(" ").trim().to_lowercase(),
        _ => {
            return Err(
                "use aiclaw sessions list, search QUERY [--open], show ID or open ID_OR_LINK"
                    .into(),
            );
        }
    };
    let mut rows = list(runtime, !query.is_empty())?;
    rows.retain(|row| {
        ["id", "title", "workdir"]
            .iter()
            .any(|key| field(row, key).to_lowercase().contains(&query))
    });
    if options.open && rows.len() == 1 {
        return transcript(runtime, field(&rows[0], "id"), true, console).await;
    }
    for (index, row) in rows.iter().enumerate() {
        let id = field(row, "id");
        let prefix = if options.open {
            format!("{}. ", index + 1)
        } else {
            String::new()
        };
        let link = if query.is_empty() {
            String::new()
        } else {
            format!("\t{LINK}{id}")
        };
        let archived = if row["archivedAt"].is_null() {
            ""
        } else {
            "\tarchived"
        };
        console
            .write(
                false,
                format!(
                    "{prefix}{id}\t{}\t{}{link}{archived}\n",
                    safe(field(row, "title")),
                    safe(field(row, "workdir"))
                ),
            )
            .await?;
    }
    if !options.open {
        return Ok(());
    }
    if rows.is_empty() {
        return Err("no matching sessions".into());
    }
    console
        .write(true, "Open result number (blank to cancel): ")
        .await?;
    let answer = input.read(false).await?.unwrap_or_default();
    if answer.trim().is_empty() {
        return Ok(());
    }
    let index = answer
        .trim()
        .parse::<usize>()
        .ok()
        .and_then(|index| index.checked_sub(1))
        .and_then(|index| rows.get(index))
        .ok_or("invalid search result number")?;
    transcript(runtime, field(index, "id"), true, console).await
}

pub fn field<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or_default()
}
