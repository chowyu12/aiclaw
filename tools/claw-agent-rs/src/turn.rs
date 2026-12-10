use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::oneshot;
use uuid::Uuid;

use crate::{
    chat_model::{ChatModel, Image, Message, read_images},
    session_store::{has_column, open_existing_for_write},
};

const WORK_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS submissions (session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  request_id TEXT NOT NULL, fingerprint TEXT NOT NULL, turn_id TEXT NOT NULL, state TEXT NOT NULL,
  payload TEXT NOT NULL, created_at INTEGER NOT NULL, PRIMARY KEY(session_id,request_id));
CREATE TABLE IF NOT EXISTS transcript (session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  message_id TEXT NOT NULL, body TEXT NOT NULL, sequence INTEGER PRIMARY KEY AUTOINCREMENT,
  UNIQUE(session_id,message_id));
";
const MAX_REPLY_BYTES: usize = 8 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Input {
    session_id: String,
    #[serde(default)]
    text: String,
    request_id: Option<String>,
    time_zone: Option<String>,
    utc_offset_minutes: Option<i32>,
    images: Option<Vec<String>>,
    audio_paths: Option<Vec<Value>>,
    references: Option<Vec<Value>>,
    attachment_claims: Option<Vec<Value>>,
    mode: Option<String>,
    #[serde(default)]
    idle_only: bool,
}

impl Input {
    fn parse(params: Value) -> Result<Self, TurnError> {
        let input: Self =
            serde_json::from_value(params).map_err(|_| TurnError::invalid("invalid params"))?;
        if input.session_id.is_empty()
            || (input.text.trim().is_empty() && input.images().is_empty())
        {
            return Err(TurnError::invalid("需要会话 ID 和消息正文或图片"));
        }
        if [
            &input.audio_paths,
            &input.references,
            &input.attachment_claims,
        ]
        .iter()
        .any(|items| items.as_ref().is_some_and(|items| !items.is_empty()))
        {
            return Err(TurnError::invalid(
                "此 Rust 内核尚未接入文档、音频和会话引用",
            ));
        }
        Ok(input)
    }

    fn images(&self) -> &[String] {
        self.images.as_deref().unwrap_or_default()
    }
}

pub struct TurnError {
    pub code: i32,
    pub message: String,
}

impl TurnError {
    pub(crate) fn invalid(message: impl Into<String>) -> Self {
        Self {
            code: -32602,
            message: message.into(),
        }
    }
    pub(crate) fn internal(error: impl ToString) -> Self {
        Self {
            code: -32603,
            message: error.to_string(),
        }
    }
}

pub enum Admission {
    Replay { turn_id: String, queued: bool },
    Queued { turn_id: String, request_id: String },
    Start(Box<Turn>),
}

pub struct Turn {
    pub session_id: String,
    pub turn_id: String,
    data_home: PathBuf,
    model_name: String,
    model: ChatModel,
    user: Value,
}

pub fn admit(
    data_home: &Path,
    app_db: Option<&Path>,
    mut payload: Value,
    busy: bool,
) -> Result<Admission, TurnError> {
    let input = Input::parse(payload.clone())?;
    let images = input.images();
    let request_id = input
        .request_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    if request_id.len() > 256 {
        return Err(TurnError::invalid("requestId is too long"));
    }
    let (fingerprint_type, digest) = if images.is_empty() {
        ("rust-text", Sha256::digest(input.text.as_bytes()))
    } else {
        let content = serde_json::to_vec(&(&input.text, images)).map_err(TurnError::internal)?;
        ("rust-images", Sha256::digest(&content))
    };
    let fingerprint = format!(
        "{fingerprint_type}:{}",
        digest
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    );
    payload["requestId"] = json!(request_id);
    let mut connection = submission_db(data_home)?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(TurnError::internal)?;
    let receipt = transaction.query_row(
        "SELECT fingerprint, turn_id, state FROM submissions WHERE session_id = ? AND request_id = ?",
        params![input.session_id, request_id],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?)),
    ).optional().map_err(TurnError::internal)?;
    if let Some((prior, turn_id, state)) = receipt {
        if prior != fingerprint {
            return Err(TurnError::invalid(
                "requestId already used for different input or by the existing kernel",
            ));
        }
        return Ok(Admission::Replay {
            turn_id,
            queued: state == "queued",
        });
    }
    if input.idle_only {
        let unfinished: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM submissions WHERE session_id=? AND state IN ('queued','running','uncertain'))",
            [&input.session_id], |row| row.get(0),
        ).map_err(TurnError::internal)?;
        if busy || unfinished {
            return Err(TurnError::invalid("请先处理运行中、待发送或待核对的消息"));
        }
    }
    let queued = busy && input.mode.as_deref() == Some("queue");
    if busy && !queued {
        return Err(TurnError::invalid("会话仍在执行，请选择排队发送"));
    }
    if !queued {
        ensure_no_running(&transaction, &input.session_id)?;
    } else {
        read_images(images.iter().map(String::as_str)).map_err(TurnError::invalid)?;
        active_session(&transaction, &input.session_id)?;
    }
    let turn_id = format!("turn_{}", Uuid::new_v4().simple());
    transaction
        .execute(
            "INSERT INTO submissions VALUES (?,?,?,?,?,?,?)",
            params![
                input.session_id,
                request_id,
                fingerprint,
                turn_id,
                if queued { "queued" } else { "running" },
                payload.to_string(),
                Utc::now().timestamp_millis()
            ],
        )
        .map_err(TurnError::internal)?;
    let admission = if queued {
        Admission::Queued {
            turn_id,
            request_id,
        }
    } else {
        Admission::Start(prepare_turn(
            &transaction,
            data_home,
            app_db,
            input,
            &request_id,
            turn_id,
        )?)
    };
    transaction.commit().map_err(TurnError::internal)?;
    Ok(admission)
}

pub(crate) fn submission_db(data_home: &Path) -> Result<Connection, TurnError> {
    let connection = open_existing_for_write(data_home)
        .map_err(TurnError::internal)?
        .ok_or_else(|| TurnError::invalid("会话不存在"))?;
    connection
        .execute_batch(WORK_SCHEMA)
        .map_err(TurnError::internal)?;
    Ok(connection)
}

fn ensure_no_running(transaction: &Transaction<'_>, session: &str) -> Result<(), TurnError> {
    let running: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM submissions WHERE session_id = ? AND state = 'running')",
            [session],
            |row| row.get(0),
        )
        .map_err(TurnError::internal)?;
    if running {
        return Err(TurnError::invalid("该会话有待核对的运行记录，请先恢复会话"));
    }
    Ok(())
}

fn active_session(
    transaction: &Transaction<'_>,
    session: &str,
) -> Result<(String, String), TurnError> {
    let query = if has_column(&transaction, "archived_at").map_err(TurnError::internal)? {
        "SELECT config,messages FROM sessions WHERE id = ? AND archived_at = 0"
    } else {
        "SELECT config,messages FROM sessions WHERE id = ?"
    };
    transaction
        .query_row(query, [session], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .optional()
        .map_err(TurnError::internal)?
        .ok_or_else(|| TurnError::invalid("会话已归档或不存在"))
}

pub(crate) fn claim(
    data_home: &Path,
    app_db: Option<&Path>,
    session: &str,
    request_id: &str,
) -> Result<Box<Turn>, TurnError> {
    let mut connection = submission_db(data_home)?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(TurnError::internal)?;
    ensure_no_running(&transaction, session)?;
    let (turn_id, payload): (String, String) = transaction.query_row(
        "SELECT turn_id,payload FROM submissions WHERE session_id=? AND request_id=? AND state='queued'",
        params![session, request_id], |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional().map_err(TurnError::internal)?
     .ok_or_else(|| TurnError::invalid("消息已离开队列"))?;
    let mut payload: Value = serde_json::from_str(&payload).map_err(TurnError::internal)?;
    payload["sessionId"] = json!(session);
    let input = Input::parse(payload)?;
    let turn = prepare_turn(&transaction, data_home, app_db, input, request_id, turn_id)?;
    transaction.execute(
        "UPDATE submissions SET state='running' WHERE session_id=? AND request_id=? AND state='queued'",
        params![session, request_id],
    ).map_err(TurnError::internal)?;
    transaction.commit().map_err(TurnError::internal)?;
    Ok(turn)
}

fn prepare_turn(
    transaction: &Transaction<'_>,
    data_home: &Path,
    app_db: Option<&Path>,
    input: Input,
    request_id: &str,
    turn_id: String,
) -> Result<Box<Turn>, TurnError> {
    let (config, checkpoint) = active_session(transaction, &input.session_id)?;
    let images = input.images();
    let config: Value = serde_json::from_str(&config).map_err(TurnError::internal)?;
    let mut history: Vec<Value> = serde_json::from_str::<Option<Vec<Value>>>(&checkpoint)
        .map_err(TurnError::internal)?
        .unwrap_or_default();
    let clock = request_time(input.time_zone.as_deref(), input.utc_offset_minutes);
    let message_id = format!("user_{}", Uuid::new_v4().simple());
    let now = Utc::now().timestamp_millis();
    let content = if input.text.trim().is_empty() {
        format!("(The user sent {} image(s) with no text.)", images.len())
    } else {
        input.text.clone()
    };
    let mut user =
        json!({"ID": message_id,"Role":"user","Content":content,"RequestID":request_id,"At":now});
    if !images.is_empty() {
        user["Images"] = json!(images);
    }
    if content != input.text {
        user["Shown"] = json!({"Text":input.text,"Images":images});
    }
    let current = format!("[Current local time for this request: {clock}]\n\n{content}");
    let instructions = session_instructions(&history, &config, &clock);
    let wire = wire_messages(&history, &instructions, &current, images)?;
    let resolved =
        crate::providers::resolve(app_db, &config["model"]).map_err(TurnError::invalid)?;
    let model = ChatModel::prepare(
        &resolved.config,
        wire,
        resolved.credential,
        resolved.allow_keyless,
    )
    .map_err(TurnError::invalid)?;
    // Older databases contain only a checkpoint. Seed the complete transcript
    // once before appending the first Rust turn so history does not lose it.
    let has_transcript: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM transcript WHERE session_id = ?)",
            [&input.session_id],
            |row| row.get(0),
        )
        .map_err(TurnError::internal)?;
    if !has_transcript {
        for (index, message) in history.iter().enumerate() {
            let fallback = format!("rust-legacy-{index}");
            let id = message["ID"]
                .as_str()
                .filter(|id| !id.is_empty())
                .unwrap_or(&fallback);
            transaction
                .execute(
                    "INSERT INTO transcript (session_id,message_id,body) VALUES (?,?,?)",
                    params![input.session_id, id, message.to_string()],
                )
                .map_err(TurnError::internal)?;
        }
    }
    history.push(user.clone());
    transaction
        .execute(
            "INSERT INTO transcript (session_id,message_id,body) VALUES (?,?,?)",
            params![input.session_id, message_id, user.to_string()],
        )
        .map_err(TurnError::internal)?;
    transaction
        .execute(
            "UPDATE sessions SET messages=?, updated_at=?, turn_count=turn_count+1,
        title=CASE WHEN title='' THEN ? ELSE title END WHERE id=?",
            params![
                json!(history).to_string(),
                now,
                if input.text.trim().is_empty() {
                    "图片消息".into()
                } else {
                    input.text.trim().chars().take(40).collect::<String>()
                },
                input.session_id
            ],
        )
        .map_err(TurnError::internal)?;
    Ok(Box::new(Turn {
        data_home: data_home.to_owned(),
        session_id: input.session_id,
        turn_id,
        model_name: config["model"]["model"].as_str().unwrap_or("").into(),
        model,
        user,
    }))
}

fn request_time(zone: Option<&str>, offset: Option<i32>) -> String {
    let timezone = zone
        .filter(|zone| zone.len() <= 128 && *zone != "Local")
        .and_then(|zone| jiff::tz::TimeZone::get(zone).ok())
        .or_else(|| {
            offset
                .filter(|offset| (-840..=840).contains(offset))
                .and_then(|offset| jiff::tz::Offset::from_seconds(offset * 60).ok())
                .map(jiff::tz::TimeZone::fixed)
        })
        .unwrap_or_else(jiff::tz::TimeZone::system);
    jiff::Timestamp::now()
        .to_zoned(timezone)
        .strftime("%F %A %R (UTC%:z)")
        .to_string()
}

fn session_instructions(history: &[Value], config: &Value, clock: &str) -> String {
    let saved = history
        .first()
        .filter(|entry| entry["Role"] == "system")
        .and_then(|entry| entry["Content"].as_str());
    let instructions = saved.or(config["instructions"].as_str()).unwrap_or("");
    format!(
        "{instructions}\nCurrent local time for this request: {clock}. Use this date for today, relative dates and scheduled events. Earlier dates in the conversation are historical."
    )
}

fn wire_messages<'a>(
    history: &'a [Value],
    instructions: &'a str,
    current: &'a str,
    images: &'a [String],
) -> Result<Vec<Message<'a>>, TurnError> {
    let current_images =
        read_images(images.iter().map(String::as_str)).map_err(TurnError::invalid)?;
    let mut messages = vec![Message {
        role: "system",
        text: instructions,
        images: Vec::new(),
    }];
    for message in history {
        let role = message["Role"].as_str().unwrap_or("");
        if role == "system" {
            continue;
        }
        if role == "tool"
            || ["ToolCalls", "audio"].iter().any(|key| {
                message[*key]
                    .as_array()
                    .is_some_and(|items| !items.is_empty())
            })
        {
            return Err(TurnError::invalid("此 Rust 内核尚未接入音频或工具历史续聊"));
        }
        if matches!(role, "user" | "assistant") {
            let text = message["Content"].as_str().unwrap_or("");
            let images = history_images(&message["Images"])?;
            if role == "assistant" && !images.is_empty() {
                return Err(TurnError::invalid("此 Rust 内核尚未接入助手图片历史续聊"));
            }
            if role == "assistant" && text.is_empty() {
                continue;
            }
            messages.push(Message { role, text, images });
        }
    }
    messages.push(Message {
        role: "user",
        text: current,
        images: current_images,
    });
    Ok(messages)
}

fn history_images(images: &Value) -> Result<Vec<Image<'_>>, TurnError> {
    let Some(images) = images.as_array() else {
        return Ok(Vec::new());
    };
    let data = images
        .iter()
        .map(|image| image.as_str().ok_or("历史图片编码无效"))
        .collect::<Result<Vec<_>, _>>()
        .map_err(TurnError::invalid)?;
    read_images(data.into_iter())
        .map_err(|error| TurnError::invalid(format!("历史图片无法读取：{error}")))
}

type Notify = Arc<dyn Fn(Value) + Send + Sync>;

impl Turn {
    pub(crate) fn abandon(self) {
        let _ = finish(
            &self.data_home,
            &self.session_id,
            &self.turn_id,
            None,
            "uncertain",
        );
    }

    pub async fn run(self, mut stop: oneshot::Receiver<()>, notify: Notify) -> Value {
        let Self {
            session_id,
            turn_id,
            data_home,
            model_name,
            model,
            user,
        } = self;
        let emit = |method, extra: Value| {
            let mut params = extra;
            params["sessionId"] = json!(session_id);
            params["turnId"] = json!(turn_id);
            notify(json!({"jsonrpc":"2.0","method":method,"params":params}));
        };
        emit("turn/started", json!({}));
        let text = user["Shown"]["Text"]
            .as_str()
            .or_else(|| user["Content"].as_str());
        let mut user_item = json!({"id":user["ID"],"kind":"userMessage","text":text,"requestId":user["RequestID"],"at":user["At"]});
        if let Some(images) = user.get("Images") {
            user_item["images"] = images.clone();
        }
        emit("item/started", json!({"item":user_item}));
        emit("item/completed", json!({"item":user_item}));
        let id = format!("msg_{}", Uuid::new_v4().simple());
        let sampling_id = format!("llm_{}", Uuid::new_v4().simple());
        let at = Utc::now().timestamp_millis();
        let mut sampling = json!({"id":sampling_id,"kind":"llm","model":model_name,"summary":model_name,"seq":1,"round":1,"startedAt":at});
        emit("item/started", json!({"item":sampling}));
        let mut output = String::new();
        let mut oversized = false;
        let result = tokio::select! {
            biased;
            _ = &mut stop => Err("已中断".to_owned()),
            result = model.stream(|delta| {
                if output.len() + delta.len() > MAX_REPLY_BYTES { oversized = true; }
                if oversized { return; }
                if output.is_empty() {
                    emit("item/started", json!({"item":{"id":id,"kind":"agentMessage","at":at}}));
                }
                output.push_str(delta);
                emit("item/delta", json!({"itemId":id,"delta":delta}));
            }) => result
        };
        let result = if oversized {
            Err("模型回复超过大小限制".into())
        } else {
            result
        };
        sampling["durationMs"] = json!(Utc::now().timestamp_millis().saturating_sub(at));
        let assistant = (!output.is_empty()).then(
            || json!({"ID":id,"Role":"assistant","Content":output,"At":at,"sampling":sampling}),
        );
        let state = if result.is_ok() {
            "completed"
        } else {
            "uncertain"
        };
        let persisted = finish(&data_home, &session_id, &turn_id, assistant.as_ref(), state);
        emit("item/completed", json!({"item":sampling}));
        if !output.is_empty() {
            emit(
                "item/completed",
                json!({"item":{"id":id,"kind":"agentMessage","text":output,"at":at}}),
            );
        }
        let final_result = persisted
            .map_err(|err| format!("保存会话失败：{err}"))
            .and(result);
        let mut params = json!({"sessionId":session_id,"turnId":turn_id});
        if let Err(error) = final_result {
            params["error"] = json!(error);
        }
        json!({"jsonrpc":"2.0","method":"turn/completed","params":params})
    }
}

fn finish(
    data_home: &Path,
    session: &str,
    turn: &str,
    assistant: Option<&Value>,
    state: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(mut connection) = open_existing_for_write(data_home)? else {
        return Err("会话库不存在".into());
    };
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if let Some(message) = assistant {
        let checkpoint: String = tx.query_row(
            "SELECT messages FROM sessions WHERE id=?",
            [session],
            |row| row.get(0),
        )?;
        let mut history: Vec<Value> = serde_json::from_str(&checkpoint)?;
        history.push(message.clone());
        tx.execute(
            "INSERT INTO transcript (session_id,message_id,body) VALUES (?,?,?)",
            params![session, message["ID"].as_str(), message.to_string()],
        )?;
        tx.execute(
            "UPDATE sessions SET messages=?,updated_at=? WHERE id=?",
            params![
                json!(history).to_string(),
                Utc::now().timestamp_millis(),
                session
            ],
        )?;
    }
    tx.execute(
        "UPDATE submissions SET state=? WHERE session_id=? AND turn_id=? AND state='running'",
        params![state, session, turn],
    )?;
    tx.commit()?;
    Ok(())
}
