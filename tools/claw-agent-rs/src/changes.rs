use std::{path::Path, sync::Mutex};

use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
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
    let mut change = FileChange {
        id: format!("change_{}", Uuid::new_v4().simple()),
        path: plan.path,
        turn_id: approval.turn.clone(),
        existed: plan.before.is_some(),
        before: plan.before.unwrap_or_default(),
        after: plan.content,
        mode: plan.mode,
        state: "pending".into(),
        created_at: Utc::now().timestamp_millis(),
        conflict: false,
    };
    save(&db, &approval.session, &change).map_err(|error| error.message)?;
    workspace.replace(
        &change.path,
        change.existed.then_some(&change.before),
        Some(&change.after),
        change.mode,
        || approval.stopped(),
    )?;
    change.state = "applied".into();
    save(&db, &approval.session, &change)
        .map_err(|error| format!("文件已写入，记录仍待核对：{}", error.message))?;
    Ok(format!(
        "已写入 {}（{} 字节）",
        change.path,
        change.after.len()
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
            change.conflict = workspace
                .as_ref()
                .and_then(|workspace| workspace.snapshot(&change.path).ok())
                .is_none_or(|snapshot| {
                    let current = snapshot.as_ref().map(|(text, _)| text.as_str());
                    !change.can_undo(current)
                });
        }
        changes.push(change);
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
        .snapshot(&change.path)
        .map_err(TurnError::invalid)?;
    let current = snapshot.as_ref().map(|(text, _)| text.as_str());
    if !change.can_undo(current) {
        return Err(TurnError::invalid("文件已有其他改动，无法撤销"));
    }
    if current == Some(change.after.as_str()) {
        change.state = "undoing".into();
        save(&db, session, &change)?;
        workspace
            .replace(
                &change.path,
                current,
                change.existed.then_some(&change.before),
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
    fn can_undo(&self, current: Option<&str>) -> bool {
        current == Some(self.after.as_str())
            || (matches!(self.state.as_str(), "pending" | "undoing")
                && current == self.existed.then_some(self.before.as_str()))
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
