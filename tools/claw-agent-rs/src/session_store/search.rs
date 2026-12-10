use std::{collections::HashSet, iter::once, path::Path};

use caseless::{Caseless, default_case_fold_str};
use rusqlite::{Error, ErrorCode};
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use super::{SUMMARY_COLUMNS, SessionSummary, has_column, list_sessions, open_read, summary};
use crate::history::{has_table, legacy_synthetic, message_id};

const MAX_RESULTS: usize = 50;
const BATCH_SIZE: usize = 10;

pub(crate) fn search_sessions(
    data_home: &Path,
    keyword: &str,
    cancel: &CancellationToken,
    partial: Option<impl Fn(&[SessionSummary])>,
) -> rusqlite::Result<Vec<SessionSummary>> {
    check_cancelled(cancel)?;
    if keyword.trim().is_empty() {
        return list_sessions(data_home, false);
    }
    let Some(mut connection) = open_read(data_home)? else {
        return Ok(Vec::new());
    };
    let flag = cancel.clone();
    connection.progress_handler(1000, Some(move || flag.is_cancelled()));
    let transaction = connection.transaction()?;
    let archived = if has_column(&transaction, "archived_at")? {
        "WHERE archived_at=0"
    } else {
        ""
    };
    let mut metadata = transaction.prepare(&format!(
        "SELECT {SUMMARY_COLUMNS}, NULL FROM sessions {archived} ORDER BY updated_at DESC, id ASC"
    ))?;
    let folded = default_case_fold_str(keyword.trim());
    let matches_metadata = |item: &SessionSummary| {
        default_case_fold_str(&item.title).contains(&folded)
            || default_case_fold_str(&item.workdir).contains(&folded)
    };
    let mut seen = HashSet::new();
    if let Some(emit) = &partial {
        let mut batch = Vec::new();
        for row in metadata.query_map([], summary)? {
            check_cancelled(cancel)?;
            let item = row?;
            if matches_metadata(&item) && seen.insert(item.id.clone()) {
                batch.push(item);
                if batch.len() == BATCH_SIZE {
                    emit(&batch);
                    batch.clear();
                }
                if seen.len() == MAX_RESULTS {
                    break;
                }
            }
        }
        if !batch.is_empty() {
            emit(&batch);
        }
    }

    let mut transcript = has_table(&transaction, "transcript")?
        .then(|| {
            transaction.prepare("SELECT body FROM transcript WHERE session_id=? ORDER BY sequence")
        })
        .transpose()?;
    let mut checkpoint = has_column(&transaction, "messages")?
        .then(|| transaction.prepare("SELECT messages FROM sessions WHERE id=?"))
        .transpose()?;
    let mut results = Vec::new();
    let mut batch = Vec::new();
    for row in metadata.query_map([], summary)? {
        check_cancelled(cancel)?;
        let mut item = row?;
        let mut has_transcript = false;
        let mut found = None;
        if let Some(query) = &mut transcript {
            let rows = query.query_map([&item.id], |row| row.get::<_, String>(0))?;
            for (index, row) in rows.enumerate() {
                check_cancelled(cancel)?;
                has_transcript = true;
                if let Ok(message) = serde_json::from_str::<SearchMessage>(&row?) {
                    found = message.hit(&folded, index);
                    if found.is_some() {
                        break;
                    }
                }
            }
        }
        if !has_transcript && let Some(query) = &mut checkpoint {
            let raw = query.query_row([&item.id], |row| row.get::<_, Option<String>>(0))?;
            if let Some(raw) = raw
                && let Ok(Some(messages)) = serde_json::from_str::<Option<Vec<SearchMessage>>>(&raw)
            {
                for (index, message) in messages.into_iter().enumerate() {
                    check_cancelled(cancel)?;
                    found = message.hit(&folded, index);
                    if found.is_some() {
                        break;
                    }
                }
            }
        }
        if let Some((snippet, id)) = found {
            item.snippet = snippet;
            item.match_item_id = id;
        } else if !matches_metadata(&item) {
            continue;
        }
        if partial.is_some() && seen.insert(item.id.clone()) {
            batch.push(results.len());
        }
        results.push(item);
        if batch.len() == BATCH_SIZE {
            emit_batch(&partial, &results, &mut batch, cancel)?;
        }
        if results.len() == MAX_RESULTS {
            break;
        }
    }
    emit_batch(&partial, &results, &mut batch, cancel)?;
    Ok(results)
}

fn emit_batch(
    partial: &Option<impl Fn(&[SessionSummary])>,
    results: &[SessionSummary],
    indices: &mut Vec<usize>,
    cancel: &CancellationToken,
) -> rusqlite::Result<()> {
    check_cancelled(cancel)?;
    if let Some(emit) = partial
        && !indices.is_empty()
    {
        let batch = indices
            .drain(..)
            .map(|index| results[index].clone())
            .collect::<Vec<_>>();
        emit(&batch);
    }
    Ok(())
}

fn check_cancelled(cancel: &CancellationToken) -> rusqlite::Result<()> {
    if cancel.is_cancelled() {
        return Err(Error::SqliteFailure(
            rusqlite::ffi::Error {
                code: ErrorCode::OperationInterrupted,
                extended_code: rusqlite::ffi::SQLITE_INTERRUPT,
            },
            None,
        ));
    }
    Ok(())
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "PascalCase")]
struct SearchMessage {
    #[serde(rename = "ID")]
    id: String,
    role: String,
    content: String,
    shown: Option<Shown>,
    #[serde(rename = "ToolCallID")]
    tool_call_id: String,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "PascalCase")]
struct Shown {
    text: String,
    hidden: bool,
}

impl SearchMessage {
    fn hit(self, folded: &str, index: usize) -> Option<(String, String)> {
        let id = match self.role.as_str() {
            "user" if self.shown.is_none() && legacy_synthetic(&self.content) => return None,
            "user" => message_id(&self.id, "user", index),
            "assistant" => message_id(&self.id, "msg", index),
            "tool" if !self.tool_call_id.is_empty() => self.tool_call_id,
            _ => return None,
        };
        let text = match self.shown {
            Some(shown) if shown.hidden => return None,
            Some(shown) => shown.text,
            None => self.content,
        };
        let offset = default_case_fold_str(&text).find(folded)?;
        let mut start = None;
        let mut folded_end = 0;
        let mut end = 0;
        for (index, char) in text.chars().enumerate() {
            folded_end += once(char)
                .default_case_fold()
                .map(char::len_utf8)
                .sum::<usize>();
            if folded_end > offset && start.is_none() {
                start = Some(index);
            }
            if folded_end >= offset + folded.len() {
                end = index + 1;
                break;
            }
        }
        let from = start?.saturating_sub(30);
        let mut chars = text.chars().skip(from);
        let excerpt: String = chars.by_ref().take(end.saturating_add(40) - from).collect();
        let prefix = if from > 0 { "…" } else { "" };
        let suffix = if chars.next().is_some() { "…" } else { "" };
        Some((format!("{prefix}{}{suffix}", excerpt.trim()), id))
    }
}
