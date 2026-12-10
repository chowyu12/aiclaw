use std::{borrow::Cow, path::Path, sync::Mutex};

use base64::{Engine, engine::general_purpose::STANDARD};
use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{
    agent_tools::{Workspace, WritePlan},
    approval::TurnApproval,
    turn::{TurnError, submission_db},
};

static WRITES: Mutex<()> = Mutex::new(());

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct FileChange {
    id: String,
    path: String,
    turn_id: String,
    before: String,
    after: String,
    existed: bool,
    mode: u32,
    state: String,
    created_at: i64,
    #[serde(default)]
    conflict: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    binary: Option<BinarySnapshot>,
}

#[derive(Deserialize, Serialize)]
struct BinarySnapshot {
    before: Option<String>,
    after: String,
}

pub(crate) fn write(
    home: &Path,
    approval: &TurnApproval,
    workspace: &Workspace,
    plan: WritePlan,
) -> Result<String, String> {
    let _lock = WRITES.lock().unwrap();
    if approval.stopped() {
        return Err("已中断".into());
    }
    let db = submission_db(home).map_err(|error| error.message)?;
    let summary = |bytes: &[u8]| -> Result<String, String> {
        if plan.binary {
            let hash: String = Sha256::digest(bytes)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            Ok(format!("Office · {} bytes · SHA-256 {hash}", bytes.len()))
        } else {
            String::from_utf8(bytes.to_vec()).map_err(|_| "文件不是 UTF-8 文本".into())
        }
    };
    let mut change = FileChange {
        id: format!("change_{}", Uuid::new_v4().simple()),
        path: plan.path,
        turn_id: approval.turn.clone(),
        existed: plan.before.is_some(),
        before: plan
            .before
            .as_deref()
            .map(summary)
            .transpose()?
            .unwrap_or_default(),
        after: summary(&plan.content)?,
        mode: plan.mode,
        state: "pending".into(),
        created_at: Utc::now().timestamp_millis(),
        conflict: false,
        binary: plan.binary.then(|| BinarySnapshot {
            before: plan.before.as_ref().map(|bytes| STANDARD.encode(bytes)),
            after: STANDARD.encode(&plan.content),
        }),
    };
    save(&db, &approval.session, &change).map_err(|error| error.message)?;
    workspace.replace_bytes(
        &change.path,
        plan.before.as_deref(),
        Some(&plan.content),
        change.mode,
        || approval.stopped(),
    )?;
    change.state = "applied".into();
    save(&db, &approval.session, &change)
        .map_err(|error| format!("文件已写入，记录仍待核对：{}", error.message))?;
    Ok(format!(
        "已写入 {}（{} 字节）",
        change.path,
        plan.content.len()
    ))
}

pub(crate) fn list(home: &Path, app_db: Option<&Path>, session: &str) -> Result<Value, TurnError> {
    let db = submission_db(home)?;
    let workspace = workspace(&db, home, app_db, session)?;
    let mut query = db
        .prepare(
            "SELECT body FROM work_state WHERE session_id=? AND kind LIKE 'change:%'
         ORDER BY json_extract(body,'$.createdAt') DESC, kind",
        )
        .map_err(TurnError::internal)?;
    let rows = query
        .query_map([session], |row| row.get::<_, String>(0))
        .map_err(TurnError::internal)?;
    let mut changes = Vec::new();
    for row in rows {
        let mut change: FileChange = serde_json::from_str(&row.map_err(TurnError::internal)?)
            .map_err(TurnError::internal)?;
        if change.state != "undone" {
            let (before, after) = change.bytes()?;
            change.conflict = workspace
                .as_ref()
                .and_then(|workspace| workspace.snapshot_bytes(&change.path).ok())
                .is_none_or(|snapshot| {
                    let current = snapshot.as_ref().map(|(bytes, _)| bytes.as_slice());
                    !change.can_undo(current, before.as_deref(), &after)
                });
        }
        let binary = change.binary.take().is_some();
        let mut row = serde_json::to_value(change).map_err(TurnError::internal)?;
        if binary {
            row["binary"] = json!(true);
        }
        changes.push(row);
    }
    Ok(json!(changes))
}

pub(crate) fn undo(
    home: &Path,
    app_db: Option<&Path>,
    session: &str,
    id: &str,
) -> Result<Value, TurnError> {
    let _lock = WRITES.lock().unwrap();
    let db = submission_db(home)?;
    let workspace = workspace(&db, home, app_db, session)?
        .ok_or_else(|| TurnError::invalid("此会话没有可写入的工作区"))?;
    let raw: String = db
        .query_row(
            "SELECT body FROM work_state WHERE session_id=? AND kind=?",
            params![session, format!("change:{id}")],
            |row| row.get(0),
        )
        .optional()
        .map_err(TurnError::internal)?
        .ok_or_else(|| TurnError::invalid("找不到文件改动"))?;
    let mut change: FileChange = serde_json::from_str(&raw).map_err(TurnError::internal)?;
    if change.state == "undone" {
        return Ok(json!({"undone":true}));
    }
    let snapshot = workspace
        .snapshot_bytes(&change.path)
        .map_err(TurnError::invalid)?;
    let current = snapshot.as_ref().map(|(bytes, _)| bytes.as_slice());
    let (before, after) = change.bytes()?;
    if !change.can_undo(current, before.as_deref(), &after) {
        return Err(TurnError::invalid("文件已有其他改动，无法撤销"));
    }
    if current == Some(after.as_ref()) {
        let before = before.map(Cow::into_owned);
        change.state = "undoing".into();
        save(&db, session, &change)?;
        workspace
            .replace_bytes(
                &change.path,
                current,
                before.as_deref(),
                change.mode,
                || false,
            )
            .map_err(TurnError::invalid)?;
    }
    change.state = "undone".into();
    change.conflict = false;
    save(&db, session, &change)?;
    Ok(json!({"undone":true}))
}

impl FileChange {
    fn bytes(&self) -> Result<(Option<Cow<'_, [u8]>>, Cow<'_, [u8]>), TurnError> {
        if let Some(binary) = &self.binary {
            let decode = |text: &str| {
                STANDARD
                    .decode(text)
                    .map(Cow::Owned)
                    .map_err(TurnError::internal)
            };
            return Ok((
                binary.before.as_deref().map(decode).transpose()?,
                decode(&binary.after)?,
            ));
        }
        Ok((
            self.existed
                .then_some(Cow::Borrowed(self.before.as_bytes())),
            Cow::Borrowed(self.after.as_bytes()),
        ))
    }

    fn can_undo(&self, current: Option<&[u8]>, before: Option<&[u8]>, after: &[u8]) -> bool {
        current == Some(after)
            || (matches!(self.state.as_str(), "pending" | "undoing") && current == before)
    }
}

fn workspace(
    db: &Connection,
    home: &Path,
    app_db: Option<&Path>,
    session: &str,
) -> Result<Option<Workspace>, TurnError> {
    let workdir: String = db
        .query_row(
            "SELECT workdir FROM sessions WHERE id=?",
            [session],
            |row| row.get(0),
        )
        .optional()
        .map_err(TurnError::internal)?
        .ok_or_else(|| TurnError::invalid("会话不存在"))?;
    Ok(Workspace::open(&workdir, home, app_db))
}

fn save(db: &Connection, session: &str, change: &FileChange) -> Result<(), TurnError> {
    let body = serde_json::to_string(change).map_err(TurnError::internal)?;
    db.execute(
        "INSERT INTO work_state(session_id,kind,body) VALUES(?,?,?)
         ON CONFLICT(session_id,kind) DO UPDATE SET body=excluded.body",
        params![session, format!("change:{}", change.id), body],
    )
    .map_err(TurnError::internal)?;
    Ok(())
}
