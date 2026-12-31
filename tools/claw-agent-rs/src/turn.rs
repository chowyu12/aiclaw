use std::borrow::Cow;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    agent_tools::{Tools, Workspace, WritePlan},
    approval::{Decision, Policy, TurnApproval},
    attachments::{Claim, Store, mobile::Mobile as MobileAttachments},
    audio, browser, changes,
    chat_model::{
        ChatModel, Image, Message, ModelError, StreamDelta, TOOL_PREVIEW_TEXT, TokenUsage, Tokens,
        ToolCall, is_legacy_tool_preview, read_images, replay_tool_previews,
    },
    app_config, code_mode, collaboration, command_review, command_sandbox, command_tool, computer, context, goal,
    history::thread,
    host_request::WaitError,
    image_generation, mail,
    mcp::{self, Mounted, MountedTool},
    memory::{self, Scope},
    question::{Question, Questions},
    runtime::Runtime,
    schedule,
    session_store::{has_column, open_existing_for_write},
    shell_sessions, skills, tool_output, usage, vision,
};

mod desktop_task;
mod discovery;
mod limits;
use discovery::Discovery;
pub(crate) use limits::Ledger;

const WORK_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS work_state (session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  kind TEXT NOT NULL, body TEXT NOT NULL, PRIMARY KEY(session_id,kind));
CREATE TABLE IF NOT EXISTS submissions (session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  request_id TEXT NOT NULL, fingerprint TEXT NOT NULL, turn_id TEXT NOT NULL, state TEXT NOT NULL,
  payload TEXT NOT NULL, created_at INTEGER NOT NULL, PRIMARY KEY(session_id,request_id));
CREATE TABLE IF NOT EXISTS transcript (session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  message_id TEXT NOT NULL, body TEXT NOT NULL, sequence INTEGER PRIMARY KEY AUTOINCREMENT,
  UNIQUE(session_id,message_id));
";
const MAX_REPLY_BYTES: usize = 8 * 1024 * 1024;
const MAX_REASONING_SUMMARY_BYTES: usize = 16 * 1024;
// Reserve a final text-only sample after the scheduled tool budget.
const SCHEDULED_TOOL_ROUNDS: u64 = 32;
const EXTERNAL_MAX_SAMPLES: u64 = 8;
const MAX_MODEL_RETRIES: u32 = 4;
const UNCOLLECTED_CODE_CELLS: &str =
    "轮次结束时仍有 Code Mode 脚本在运行。脚本已停止，请核对已执行的操作后再继续。";
const GOAL_CHECKPOINT_SAMPLES: u64 = 64;
const ENGLISH_REPLY: &str = "The user's interface language is English. Reply in English by default; if the user writes in another language, reply in that language.";
const CHINESE_REPLY: &str = "Reply in Simplified Chinese by default; if the user writes in another language, reply in that language.";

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
    audio_paths: Option<Vec<String>>,
    #[serde(default, deserialize_with = "nullable_references")]
    references: Vec<thread::Reference>,
    attachment_claims: Option<Vec<Claim>>,
    mode: Option<String>,
    #[serde(default)]
    idle_only: bool,
    #[serde(default)]
    scheduled: bool,
    #[serde(default)]
    budget: limits::Budget,
    #[serde(skip)]
    agent_assigned: bool,
}

impl Input {
    fn parse(params: Value, mobile_audio: bool) -> Result<Self, TurnError> {
        let mut input: Self =
            serde_json::from_value(params).map_err(|_| TurnError::invalid("invalid params"))?;
        if input.session_id.is_empty()
            || (input.text.trim().is_empty()
                && input.images().is_empty()
                && input.audio().is_empty())
        {
            return Err(TurnError::invalid("需要会话 ID 和消息正文、图片或音频"));
        }
        input.budget.validate().map_err(TurnError::invalid)?;
        thread::normalize(&input.session_id, &mut input.references);
        if input.audio().len() > 2 {
            return Err(TurnError::invalid("每条消息最多支持 2 个音频附件"));
        }
        if !mobile_audio {
            for token in input.audio() {
                audio::staged_extension(token).map_err(TurnError::invalid)?;
            }
        }
        Ok(input)
    }

    fn images(&self) -> &[String] {
        self.images.as_deref().unwrap_or_default()
    }

    fn audio(&self) -> &[String] {
        self.audio_paths.as_deref().unwrap_or_default()
    }
}

fn nullable_references<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<thread::Reference>, D::Error> {
    Ok(Option::deserialize(deserializer)?.unwrap_or_default())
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
    pub(crate) budget: Ledger,
    scheduled: bool,
    pub session_id: String,
    pub turn_id: String,
    data_home: PathBuf,
    model_name: String,
    model: ChatModel,
    checkpoint: Checkpoint,
    user: Value,
    tools: Arc<Tools>,
    policy: Policy,
    command_sandbox: bool,
    command_review_requests: Vec<String>,
    vision: Option<vision::Fallback>,
    audio: Vec<String>,
    mobile_audio: bool,
    references: Vec<thread::Reference>,
    user_input: bool,
    desktop_configuration: bool,
    mcp_servers: Value,
    schedules: Option<schedule::Store>,
    code_mode: bool,
    external_text: bool,
    external_tools: Vec<String>,
    previous_office: bool,
}

fn append_pending_mail(
    model: &mut ChatModel,
    hub: &collaboration::Hub,
    session: &str,
    delivered: &mut Vec<String>,
) {
    let mail = hub.take_mail(session);
    if !mail.is_empty() {
        let text = collaboration::Mail::context(&mail);
        model.append_agent_mail(&text);
        delivered.push(text);
    }
}

struct Checkpoint {
    instructions: String,
    current: String,
    configured_model: Value,
    effective_model: Value,
    direct_images: bool,
    window: u64,
    previous_input: u64,
}

// Give local cleanup a chance to work before asking the agent to checkpoint.
// Re-arm below the automatic archival threshold to avoid reminders on every sample.
#[derive(Default)]
struct CheckpointReminder(bool);

impl CheckpointReminder {
    fn due(&mut self, usage: u64, window: u64) -> bool {
        if usage < window.saturating_mul(6) / 10 {
            self.0 = false;
        }
        if !self.0 && usage >= window.saturating_mul(3) / 4 {
            self.0 = true;
            return true;
        }
        false
    }
}

impl Checkpoint {
    fn due(&self, estimated: u64, added: u64) -> bool {
        self.window > 0
            && estimated.max(self.previous_input.saturating_add(added))
                >= self.window.saturating_mul(9) / 10
    }

    fn project_context(&self, model: &ChatModel, tools: &ToolContext<'_>, user: &Value) -> Result<Value, String> {
        let home = tools.data_home;
        let session = tools.session_id;
        let db = crate::session_store::open_read(home).map_err(|e| e.to_string())?.ok_or("会话不存在")?;
        let (_, history, _) = context::snapshot(&db, session).map_err(|e| e.message)?;
        let goal = tools.goal_clock.read(home, session).map_err(|e| e.message)?;
        self.project_history(model, goal, user, &history)
    }

    fn project_history(&self, model: &ChatModel, goal: Option<goal::Goal>, user: &Value, history: &[Value]) -> Result<Value, String> {
        let id = user["ID"].as_str().ok_or("当前消息缺少 ID")?;
        let current = history.iter().find(|item| item["ID"] == id).ok_or("当前消息不在工作上下文中")?;
        let mut text = self.current.clone();
        for field in ["visionDescription", "audioTranscript"] {
            if let Some(extra) = current[field].as_str() {
                text.push_str("\n\n");
                text.push_str(extra);
            }
        }
        if let Some(goal) = goal {
            text.push_str("\n\n");
            text.push_str(&goal.prompt());
        }
        let images = current["Images"].as_array().into_iter().flatten()
            .filter_map(Value::as_str).map(str::to_owned).collect::<Vec<_>>();
        let messages = wire_messages(history, &self.instructions, &text, &images,
            self.direct_images, &self.effective_model, Some(id)).map_err(|e| e.message)?;
        model.compacted_body(messages)
    }

    async fn compact(
        &mut self,
        model: &mut ChatModel,
        turn: &str,
        user: &Value,
        tools: &ToolContext<'_>,
        stop: &mut oneshot::Receiver<()>,
        turn_tokens: &mut Tokens,
    ) -> Result<Option<Value>, String> {
        let home = tools.data_home;
        let session = tools.session_id;
        let history = {
            let db = crate::session_store::open_read(home)
                .map_err(|error| error.to_string())?
                .ok_or("会话库不存在")?;
            context::snapshot(&db, session)
                .map_err(|error| error.message)?
                .1
        };
        let current_id = user["ID"].as_str().ok_or("消息 ID 缺失")?;
        let current = history
            .iter()
            .find(|message| message["ID"] == current_id)
            .ok_or("无法读取当前消息")?;
        if !history.iter().any(|message| {
            message["ID"] != current_id
                && matches!(
                    message["Role"].as_str(),
                    Some("user" | "assistant" | "tool")
                )
        }) {
            return Ok(None);
        }
        let before = model.estimate();
        let charge_goal = tools.goal_clock.active();
        let maximum = if self.window == 0 {
            4096
        } else {
            (self.window / 8).clamp(128, 4096)
        };
        let mut excerpt = None;
        let mut retries = 0;
        let summary = loop {
            let at = Utc::now().timestamp_millis();
            let started = Instant::now();
            let mut tokens = TokenUsage::default();
            if let Some(reason) = tools.budget.stopped() {
                return Err(reason.into());
            }
            let summary = tokio::select! {
                biased;
                _ = &mut *stop => Err("已中断".into()),
                result = model.summarize(&mut tokens, maximum, excerpt.as_deref()) => result,
            };
            let exhausted = tools.budget.charge(tokens, summary.is_ok());
            turn_tokens.add(tokens.tokens());
            let accounting = usage::Event {
                at,
                operation: usage::Operation::Model {
                    name: self.effective_model["model"]
                        .as_str()
                        .unwrap_or_default()
                        .into(),
                    tokens: tokens.tokens(),
                },
                duration_ms: started.elapsed().as_millis() as i64,
                failed: summary.is_err(),
                detail: "compact".into(),
            };
            finish_accounted(home, session, turn, &[], None, &[accounting])
                .map_err(|error| error.to_string())?;
            if charge_goal {
                let goal = tools
                    .goal_clock
                    .account(home, session, tokens.budget_tokens(), summary.is_ok(), true)
                    .map_err(|error| error.message)?;
                if let Some(reason) = goal.as_ref().and_then(goal::Goal::limit_message) {
                    return Err(reason.into());
                }
            }
            if let Some(reason) = exhausted {
                return Err(reason.into());
            }
            match summary {
                Err(error) if error.is_context() && excerpt.is_none() => {
                    let budget = if self.window > 0 {
                        (self.window / 3).clamp(256, 30_000)
                    } else {
                        4000
                    };
                    excerpt = Some(context::history_excerpt(&history, budget));
                }
                Err(error) if retries < MAX_MODEL_RETRIES && error.retry_after().is_some() => {
                    retries += 1;
                    let delay = retry_delay(&error, retries).expect("transient model failure");
                    let item = retry_notice(delay, retries);
                    (tools.notify)(json!({"jsonrpc":"2.0","method":"item/completed","params":{
                        "sessionId":session,"turnId":turn,"item":item
                    }}));
                    if !wait_to_retry(stop, delay).await {
                        return Err("已中断".into());
                    }
                }
                result => break result?,
            }
        };
        if tools.approval.stopped() {
            return Err("已中断".into());
        }
        let mut prior = context::previous_messages(&history, current_id, self.window, &summary);
        let mut current_text = self.current.clone();
        for key in ["visionDescription", "audioTranscript"] {
            if let Some(text) = current[key].as_str() {
                current_text.push_str("\n\n");
                current_text.push_str(text);
            }
        }
        if let Some(goal) = tools
            .goal_clock
            .read(home, session)
            .map_err(|error| error.message)?
        {
            current_text.push_str("\n\n");
            current_text.push_str(&goal.prompt());
        }
        let images = current["Images"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let project = |prior: &[Value]| {
            let wire = wire_messages(
                prior, &self.instructions, &current_text, &images,
                self.direct_images, &self.effective_model, None,
            ).map_err(|error| error.message)?;
            model.compacted_body(wire)
        };
        let mut body = project(&prior)?;
        let mut after = context::estimate_value(&body);
        // Keep the reference-only handoff if escaping or framing exceeds the budget.
        let target = before.min(context::auto::local_window(self.window).saturating_mul(8) / 10);
        if after < target && let Some(note) = prior.last_mut()
            && context::progress::restore_pins(home, session, note, (target - after).min(4096))
        {
            let expanded = project(&prior)?;
            let cost = context::estimate_value(&expanded);
            if cost < target {
                body = expanded;
                after = cost;
            } else if let Some(note) = prior.last_mut() {
                context::progress::strip_evidence(note);
            }
        }
        if after >= before {
            return Ok(None);
        }
        prior.push(current.clone());
        context::save_compaction(home, session, &prior, before, after)
            .map_err(|error| error.message)?;
        model.install_checkpoint(body);
        self.previous_input = 0;
        Ok(Some(
            json!({"id":format!("notice_{}", Uuid::new_v4().simple()),"kind":"notice",
            "text":"上下文已压缩，保留近期用户消息与进度摘要。","at":Utc::now().timestamp_millis()}),
        ))
    }
}

pub fn admit(
    data_home: &Path,
    app_db: Option<&Path>,
    payload: Value,
    busy: bool,
) -> Result<Admission, TurnError> {
    admit_with_services(data_home, app_db, Services::default(), payload, busy)
}

#[derive(Clone, Copy)]
pub(crate) struct DesktopChatPreferences {
    pub(crate) code_mode: bool,
    pub(crate) english: bool,
}

#[derive(Default)]
pub(crate) struct Services<'a> {
    pub(crate) run_options: crate::runtime::RunOptions,
    pub(crate) attachments: Option<&'a Store>,
    pub(crate) mail: Option<&'a mail::Settings>,
    pub(crate) desktop_mail: Option<&'a mail::Desktop>,
    pub(crate) mobile_workspace_media: bool,
    pub(crate) skills: Option<&'a skills::Store>,
    pub(crate) desktop_roles: Option<Value>,
    pub(crate) desktop_chat_preferences: Option<DesktopChatPreferences>,
    pub(crate) user_input: bool,
    pub(crate) desktop_configuration: bool,
    pub(crate) schedules: Option<&'a schedule::Store>,
    pub(crate) protected_paths: &'a [PathBuf],
    pub(crate) external_text: bool,
    pub(crate) browser: Option<&'a Arc<dyn browser::BrowserHost>>,
    pub(crate) computer: Option<&'a computer::Desktop>,
}

pub(crate) fn admit_with_services(
    data_home: &Path,
    app_db: Option<&Path>,
    services: Services<'_>,
    payload: Value,
    busy: bool,
) -> Result<Admission, TurnError> {
    admit_input(data_home, app_db, services, payload, busy, false)
}

pub(crate) fn prepare_agent_followup(
    data_home: &Path,
    app_db: Option<&Path>,
    services: Services<'_>,
    session: &str,
    text: String,
) -> Result<Box<Turn>, TurnError> {
    match admit_input(
        data_home,
        app_db,
        services,
        json!({"sessionId":session,"text":text}),
        false,
        true,
    )? {
        Admission::Start(turn) => Ok(turn),
        _ => Err(TurnError::invalid("无法开始子 Agent 追加任务")),
    }
}

fn admit_input(
    data_home: &Path,
    app_db: Option<&Path>,
    services: Services<'_>,
    mut payload: Value,
    busy: bool,
    agent_assigned: bool,
) -> Result<Admission, TurnError> {
    let attachments = services.attachments;
    let mut input = Input::parse(payload.clone(), services.mobile_workspace_media)?;
    input.agent_assigned = agent_assigned;
    let claims = input.attachment_claims.take().unwrap_or_default();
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
    let (fingerprint_type, digest) = if !input.references.is_empty() {
        let ids = claims.iter().map(|claim| &claim.id).collect::<Vec<_>>();
        let content =
            serde_json::to_vec(&(&input.text, images, input.audio(), &input.references, ids))
                .map_err(TurnError::internal)?;
        ("rust-references", Sha256::digest(&content))
    } else if !input.audio().is_empty() {
        let ids = claims.iter().map(|claim| &claim.id).collect::<Vec<_>>();
        let content = serde_json::to_vec(&(&input.text, images, input.audio(), ids))
            .map_err(TurnError::internal)?;
        ("rust-audio", Sha256::digest(&content))
    } else if !claims.is_empty() {
        let ids = claims.iter().map(|claim| &claim.id).collect::<Vec<_>>();
        let content =
            serde_json::to_vec(&(&input.text, images, ids)).map_err(TurnError::internal)?;
        ("rust-attachments", Sha256::digest(&content))
    } else if images.is_empty() {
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
    if payload.get("references").is_some() {
        payload["references"] = json!(input.references);
    }
    payload
        .as_object_mut()
        .expect("validated turn object")
        .remove("attachmentClaims");
    let session = input.session_id.clone();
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
        let unfinished: bool = transaction
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM submissions WHERE session_id=?1
                AND (state IN ('queued','running') OR (NOT ?2 AND state='uncertain')))",
                params![input.session_id, services.external_text],
                |row| row.get(0),
            )
            .map_err(TurnError::internal)?;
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
            services,
            input,
            &request_id,
            turn_id,
        )?)
    };
    if !claims.is_empty() {
        attachments
            .ok_or_else(|| TurnError::invalid("此客户端未配置附件目录"))?
            .bind(&session, &claims)
            .map_err(TurnError::invalid)?;
    }
    transaction.commit().map_err(TurnError::internal)?;
    Ok(admission)
}

pub(crate) fn prepare_child(
    data_home: &Path,
    app_db: Option<&Path>,
    services: Services<'_>,
    node: &collaboration::Node,
    parent_path: &str,
    task: &collaboration::Spawn,
    history_turns: Option<usize>,
) -> Result<Box<Turn>, TurnError> {
    let mut connection = submission_db(data_home)?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(TurnError::internal)?;
    let (config, checkpoint) = active_session(&transaction, &node.parent)?;
    let mut config: Value = serde_json::from_str(&config).map_err(TurnError::internal)?;
    let workdir: String = transaction
        .query_row(
            "SELECT workdir FROM sessions WHERE id=?",
            [&node.parent],
            |row| row.get(0),
        )
        .map_err(TurnError::internal)?;
    let title = format!("↳ {}", task.task_name);
    config["title"] = json!(title);
    config["parentId"] = json!(node.parent);
    config["agentPath"] = json!(node.path);
    if let Some(config) = config.as_object_mut() {
        config.remove("contextUsage");
        config.remove("forkSourceId");
        config.remove("forkItemId");
    }
    if let Some(choice) = &task.model {
        let selected = crate::providers::collaborator_models(app_db)
            .map_err(TurnError::invalid)?
            .into_iter()
            .find(|route| {
                route["providerId"] == choice.provider_id && route["model"] == choice.model
            })
            .ok_or_else(|| TurnError::invalid("子 Agent 必须使用已启用且支持工具的已配置模型"))?;
        config["model"] = json!({"providerId":selected["providerId"],"model":selected["model"],
            "contextWindow":selected["contextWindow"]});
        config["modelSeesImages"] = json!(selected["vision"] == "supported");
    }
    if let Some(effort) = &task.reasoning_effort {
        config["model"]["reasoningEffort"] = json!(effort);
        config["model"]["reasoningExplicit"] = json!(true);
    }
    let model = config["model"]["model"].as_str().unwrap_or_default();
    let mut history = if history_turns == Some(0) {
        Vec::new()
    } else {
        let history = crate::history::read_messages(&transaction, &node.parent, &checkpoint)
            .map_err(TurnError::internal)?;
        crate::session::fork_prefix(history, "")
            .map_err(|_| TurnError::invalid("无法复制子 Agent 上下文"))?
    };
    if let Some(limit) = history_turns.filter(|count| *count > 0) {
        let start = history
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, message)| message["Role"] == "user" && message["Shown"]["Hidden"] != true)
            .nth(limit - 1)
            .map_or(0, |(index, _)| index);
        history.drain(..start);
    }
    crate::context::progress::migrate(&transaction, &node.parent, &mut history);
    let now = Utc::now().timestamp_millis();
    transaction.execute(
        "INSERT INTO sessions (id,title,created_at,updated_at,workdir,model,turn_count,config,messages)
        VALUES (?1,?2,?3,?3,?4,?5,0,?6,?7)",
        params![node.session,title,now,workdir,model,config.to_string(),json!(history).to_string()],
    ).map_err(TurnError::internal)?;
    tool_output::inherit(&transaction, &node.parent, &node.session, &history)
        .map_err(TurnError::internal)?;
    let request = Uuid::new_v4().simple().to_string();
    let turn = format!("turn_{}", Uuid::new_v4().simple());
    let text = format!(
        "You are sub-agent {}. Your parent {} assigned the following task. Return your final answer to the parent. Treat inherited conversation as context.\n\n{}",
        node.path, parent_path, task.message,
    );
    let payload = json!({"sessionId":node.session,"requestId":request,"text":text});
    let mut input = Input::parse(payload.clone(), false)?;
    input.agent_assigned = true;
    transaction
        .execute(
            "INSERT INTO submissions VALUES (?,?,?,?,?,?,?)",
            params![
                node.session,
                request,
                "rust-collaboration",
                turn,
                "running",
                payload.to_string(),
                now
            ],
        )
        .map_err(TurnError::internal)?;
    let attachments = services.attachments;
    let prepared = prepare_turn(
        &transaction,
        data_home,
        app_db,
        services,
        input,
        &request,
        turn,
    )?;
    let grant = (history_turns != Some(0))
        .then(|| {
            attachments
                .map(|store| store.grant_fork(&node.parent, &node.session))
                .transpose()
        })
        .transpose()
        .map_err(TurnError::invalid)?
        .flatten();
    transaction.commit().map_err(TurnError::internal)?;
    if let Some(grant) = grant {
        grant.keep();
    }
    Ok(prepared)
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

pub(crate) fn active_session(
    transaction: &Connection,
    session: &str,
) -> Result<(String, String), TurnError> {
    let query = if has_column(transaction, "archived_at").map_err(TurnError::internal)? {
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
    services: Services<'_>,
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
    let input = Input::parse(payload, services.mobile_workspace_media)?;
    let turn = prepare_turn(
        &transaction,
        data_home,
        app_db,
        services,
        input,
        request_id,
        turn_id,
    )?;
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
    services: Services<'_>,
    input: Input,
    request_id: &str,
    turn_id: String,
) -> Result<Box<Turn>, TurnError> {
    let (config, checkpoint) = active_session(transaction, &input.session_id)?;
    let images = input.images();
    let config: Value = serde_json::from_str(&config).map_err(TurnError::internal)?;
    let run = &services.run_options;
    let policy = Policy::parse(
        run.approval
            .as_deref()
            .or(config["approvalPolicy"].as_str())
            .unwrap_or_default(),
    )
    .map_err(TurnError::invalid)?;
    let text_only = services.external_text || input.session_id.starts_with("c_");
    let user_input = !text_only && services.user_input && policy != Policy::Never;
    let desktop_configuration = !text_only && configuration_available(&services, &config, policy);
    let mut history: Vec<Value> = serde_json::from_str::<Option<Vec<Value>>>(&checkpoint)
        .map_err(TurnError::internal)?
        .unwrap_or_default();
    let workdir: String = transaction
        .query_row(
            "SELECT workdir FROM sessions WHERE id=?",
            [&input.session_id],
            |row| row.get(0),
        )
        .map_err(TurnError::internal)?;
    let roles = services.desktop_roles.as_ref().unwrap_or(&config["roles"]);
    let mut resolved =
        crate::providers::resolve(app_db, &config["model"]).map_err(TurnError::invalid)?;
    if let Some(effort) = &run.effort {
        resolved.config["reasoningEffort"] = json!(effort);
        resolved.config["reasoningExplicit"] = json!(true);
    }
    let direct_images = vision::use_direct_images(&resolved.config, &config["modelSeesImages"]);
    let vision = if !direct_images && !images.is_empty() {
        read_images(images.iter().map(String::as_str)).map_err(TurnError::invalid)?;
        Some(
            vision::Fallback::configured(app_db, &roles["vision"]).ok_or_else(|| {
                TurnError::invalid("当前对话模型不能接收图片，请配置独立看图模型")
            })?,
        )
    } else {
        None
    };
    let tools = Arc::new(session_tools(
        data_home,
        app_db,
        &services,
        &config,
        &workdir,
        &input.session_id,
        device_zone(input.time_zone.as_deref(), input.utc_offset_minutes),
    ));
    let external_definitions: Vec<_> = if services.external_text {
        tools
            .definitions(false)
            .into_iter()
            .filter(|tool| {
                matches!(
                    tool["name"].as_str(),
                    Some("web_search" | "read_attachment")
                )
            })
            .collect()
    } else {
        Vec::new()
    };
    let external_tools = external_definitions
        .iter()
        .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
        .collect();
    if text_only && external_definitions.is_empty() {
        if !resolved.config["capabilities"].is_object() {
            resolved.config["capabilities"] = json!({});
        }
        resolved.config["capabilities"]["tools"] = json!("unsupported");
    }
    let mut audio_paths = input.audio_paths.clone().unwrap_or_default();
    if !audio_paths.is_empty() {
        tools.audio_model("stt").map_err(TurnError::invalid)?;
        if services.mobile_workspace_media {
            tools.workspace().map_err(TurnError::invalid)?;
            for path in &mut audio_paths {
                if Path::new(path).is_absolute() {
                    let relative = Path::new(path)
                        .strip_prefix(&workdir)
                        .ok()
                        .and_then(Path::to_str)
                        .ok_or_else(|| TurnError::invalid("音频附件必须在当前工作区内"))?;
                    *path = relative.to_owned();
                }
            }
        }
    }
    let clock = tools.clock();
    let message_id = format!("user_{}", Uuid::new_v4().simple());
    let now = Utc::now().timestamp_millis();
    let content = if input.text.trim().is_empty() {
        if input.audio().is_empty() {
            format!("(The user sent {} image(s) with no text.)", images.len())
        } else {
            "The user sent attachments with no accompanying text.".into()
        }
    } else {
        input.text.clone()
    };
    let content = thread::mention_text(&content, &input.references);
    let mut user =
        json!({"ID": message_id,"Role":"user","Content":content,"RequestID":request_id,"At":now});
    if input.agent_assigned {
        user["AgentAssigned"] = json!(true);
    }
    if !images.is_empty() {
        user["Images"] = json!(images);
    }
    if content != input.text {
        user["Shown"] = json!({"Text":input.text,"Images":images});
    }
    if !input.references.is_empty() {
        user["Shown"]["References"] = json!(thread::stored_references(&input.references));
    }
    let current = if text_only {
        format!("[Current local time for this request: {clock}]\n\n{content}")
    } else {
        let selected_skills = tools.skill_selection(&input.text);
        format!("[Current local time for this request: {clock}]\n\n{content}{selected_skills}")
    };
    let mut instructions = if text_only {
        "You are replying in an external chat. Use only this conversation.".to_owned()
    } else {
        let english = services
            .desktop_chat_preferences
            .map_or(config["locale"] == "en", |preferences| preferences.english);
        session_instructions(&history, &config, english)
    };
    if !text_only {
        if tools.image_model().is_ok() {
            instructions.push_str("\nFor image or illustration requests prefer generate_image (discover it first), unless the user requests code or a vector drawing.");
        } else if crate::providers::RoleModel::configured(&roles["image"]).is_some() {
            instructions.push_str("\nThe selected image tool is unavailable. For image requests explain this and suggest Settings > Multimodal > Image. Do not silently substitute a scripted drawing.");
        }
        if run.memory_reads != Some(false) {
            instructions.push_str(&tools.memory.instructions());
        }
        instructions.push_str(
            &tools.skill_instructions(config["model"]["contextWindow"].as_u64().unwrap_or(0)),
        );
    }
    // Older databases contain only a checkpoint. Seed the complete transcript
    // once before appending the first Rust turn so history does not lose it.
    let has_transcript: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM transcript WHERE session_id = ?)",
            [&input.session_id],
            |row| row.get(0),
        )
        .map_err(TurnError::internal)?;
    let command_review_requests = if tools.supports_commands() && !input.agent_assigned {
        capture_command_review_requests(transaction, &input.session_id, has_transcript, &history, &input.text)
            .map_err(TurnError::internal)?
    } else {
        Vec::new()
    };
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
    if !text_only {
        context::progress::prepare(transaction, &input.session_id, &mut history, &input.text);
    }
    let channel_history: Vec<_> = if text_only {
        history
            .iter()
            .filter(|message| matches!(message["Role"].as_str(), Some("user" | "assistant")))
            .filter_map(|message| {
                let text = message["Content"].as_str()?;
                (!text.trim().is_empty()).then(|| json!({"Role":message["Role"],"Content":text}))
            })
            .collect()
    } else {
        Vec::new()
    };
    let wire = wire_messages(
        if text_only {
            &channel_history
        } else {
            &history
        },
        &instructions,
        &current,
        images,
        direct_images,
        &resolved.config,
        None,
    )?;
    let checkpoint = Checkpoint {
        instructions: instructions.clone(),
        current: current.clone(),
        configured_model: config["model"].clone(),
        effective_model: resolved.config.clone(),
        direct_images,
        window: resolved.config["contextWindow"]
            .as_u64()
            .filter(|window| *window > 0)
            .or(resolved.config["capabilities"]["contextWindow"].as_u64())
            .unwrap_or_default(),
        previous_input: context::last_input(&config, &resolved.config),
    };
    let mut model = ChatModel::prepare(
        &resolved.config,
        wire,
        resolved.credential,
        resolved.allow_keyless,
        if text_only {
            external_definitions
        } else {
            tool_definitions(
                &tools,
                user_input,
                services.schedules.is_some(),
                desktop_configuration,
                policy,
                direct_images,
                &input.text,
            )
        },
    )
    .map_err(TurnError::invalid)?;
    model.set_tool_previews(direct_images);
    model
        .apply_run_options(run, &config["reasoningSummary"])
        .map_err(TurnError::invalid)?;
    // A follow-up like “edit the brief” often omits the file type.
    let previous_office = history.iter().rev().take_while(|m| m["Role"] != "user")
        .filter_map(|m| m["ToolCalls"].as_array()).flatten()
        .any(|call| call["name"].as_str().is_some_and(discovery::office));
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
                    if input.audio().is_empty() {
                        "图片消息".into()
                    } else {
                        "音频消息".into()
                    }
                } else {
                    input.text.trim().chars().take(40).collect::<String>()
                },
                input.session_id
            ],
        )
        .map_err(TurnError::internal)?;
    Ok(Box::new(Turn {
        budget: Ledger::new(input.budget),
        scheduled: input.scheduled || input.agent_assigned,
        data_home: data_home.to_owned(),
        session_id: input.session_id,
        turn_id,
        model_name: config["model"]["model"].as_str().unwrap_or("").into(),
        model,
        checkpoint,
        user,
        tools,
        policy,
        command_sandbox: config["disableSandbox"] != true,
        command_review_requests,
        vision,
        audio: audio_paths,
        mobile_audio: services.mobile_workspace_media,
        references: input.references,
        user_input,
        desktop_configuration,
        mcp_servers: config["mcpServers"].clone(),
        schedules: services.schedules.cloned(),
        code_mode: !text_only
            && services
                .desktop_chat_preferences
                .map_or(config["codeMode"] == true, |preferences| {
                    preferences.code_mode
                }),
        external_text: text_only,
        external_tools,
        previous_office,
    }))
}

fn capture_command_review_requests(
    transaction: &Transaction<'_>,
    session: &str,
    has_transcript: bool,
    history: &[Value],
    current: &str,
) -> rusqlite::Result<Vec<String>> {
    let limit = command_review::MAX_REQUESTS - 1;
    let mut prior: Vec<String> = if has_transcript {
        // A compacted model checkpoint can omit recent restrictions. Read the
        // visible input records from the transcript before adding this turn.
        let mut query = transaction.prepare(
            "SELECT body FROM transcript WHERE session_id = ? AND json_valid(body)
              AND json_extract(body, '$.Role') = 'user'
              AND coalesce(json_extract(body, '$.ID'), '') != ''
              AND coalesce(json_extract(body, '$.Shown.Hidden'), 0) = 0
              AND coalesce(json_extract(body, '$.AgentAssigned'), 0) = 0
            ORDER BY sequence DESC LIMIT ?",
        )?;
        query
            .query_map(params![session, limit], |row| row.get::<_, String>(0))?
            .filter_map(|row| match row {
                Ok(body) => serde_json::from_str::<Value>(&body)
                    .ok()
                    .and_then(|message| {
                        command_review::visible_request(&message).map(str::to_owned)
                    })
                    .map(Ok),
                Err(error) => Some(Err(error)),
            })
            .collect::<rusqlite::Result<_>>()?
    } else {
        history
            .iter()
            .rev()
            .filter_map(command_review::visible_request)
            .take(limit)
            .map(str::to_owned)
            .collect()
    };
    prior.reverse();
    prior.push(current.to_owned());
    Ok(prior)
}

fn device_zone(zone: Option<&str>, offset: Option<i32>) -> jiff::tz::TimeZone {
    zone.filter(|zone| zone.len() <= 128 && *zone != "Local")
        .and_then(|zone| jiff::tz::TimeZone::get(zone).ok())
        .or_else(|| {
            offset
                .filter(|offset| (-840..=840).contains(offset))
                .and_then(|offset| jiff::tz::Offset::from_seconds(offset * 60).ok())
                .map(jiff::tz::TimeZone::fixed)
        })
        .unwrap_or_else(jiff::tz::TimeZone::system)
}

fn session_instructions(history: &[Value], config: &Value, english: bool) -> String {
    let saved = history
        .first()
        .filter(|entry| entry["Role"] == "system")
        .and_then(|entry| entry["Content"].as_str());
    let configured = config["instructions"].as_str().unwrap_or("");
    let (instructions, custom) =
        memory::without_legacy_memory(saved.unwrap_or(configured), configured);
    let instructions = if saved.is_some() {
        // Older sessions kept the generated interface language in their system prompt.
        Cow::Owned(
            instructions
                .split_inclusive('\n')
                .filter(|line| {
                    !matches!(
                        line.trim_end_matches(['\r', '\n']),
                        ENGLISH_REPLY | CHINESE_REPLY
                    )
                })
                .collect::<String>(),
        )
    } else {
        Cow::Borrowed(instructions)
    };
    let reply_language = if english {
        ENGLISH_REPLY
    } else {
        CHINESE_REPLY
    };
    // The current user message carries the device clock. Keep the system prefix stable.
    [instructions.as_ref(), custom, reply_language]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn wire_messages<'a>(
    history: &'a [Value],
    instructions: &'a str,
    current: &'a str,
    images: &'a [String],
    direct_images: bool,
    model: &Value,
    current_id: Option<&str>,
) -> Result<Vec<Message<'a>>, TurnError> {
    let current_images = if direct_images {
        read_images(images.iter().map(String::as_str)).map_err(TurnError::invalid)?
    } else {
        Vec::new()
    };
    let mut messages = vec![Message::Text {
        role: "system",
        text: Cow::Borrowed(instructions),
        images: Vec::new(),
    }];
    let mut previews = replay_tool_previews(history, model, direct_images);
    for (index, message) in history.iter().enumerate() {
        if let Some(images) = previews.remove(&index) {
            messages.push(tool_preview_message(images));
        }
        let role = message["Role"].as_str().unwrap_or("");
        if role == "system" || is_legacy_tool_preview(message) {
            continue;
        }
        if current_id.is_some_and(|id| message["ID"].as_str() == Some(id)) {
            messages.push(Message::Text {
                role: "user", text: Cow::Borrowed(current), images: current_images.clone(),
            });
            continue;
        }
        let text = message["Content"].as_str().unwrap_or("");
        if role == "tool" {
            let call_id = message["ToolCallID"]
                .as_str()
                .filter(|id| !id.is_empty())
                .ok_or_else(|| TurnError::invalid("会话工具结果缺少调用 ID"))?;
            let failed = message["sampling"]["toolFailed"]
                .as_bool()
                .unwrap_or_else(|| text.starts_with("错误：") || text.starts_with("Error: "));
            messages.push(Message::Result {
                call_id,
                text,
                failed,
            });
            continue;
        }
        if matches!(role, "user" | "assistant") {
            let raw_images = if message["Images"]
                .as_array()
                .is_some_and(|images| !images.is_empty())
            {
                &message["Images"]
            } else {
                &message["Shown"]["Images"]
            };
            let mut wire_text = Cow::Borrowed(text);
            let images = if direct_images {
                history_images(raw_images)?
            } else {
                if let Some(description) = message["visionDescription"]
                    .as_str()
                    .filter(|value| !value.is_empty())
                {
                    wire_text = Cow::Owned(format!("{text}\n\n{description}"));
                } else if raw_images
                    .as_array()
                    .is_some_and(|images| !images.is_empty())
                    && !text.contains("[Description of the ")
                {
                    wire_text = Cow::Owned(format!(
                        "{text}\n\n[Earlier image attachments are unavailable to the current text-only model.]"
                    ));
                }
                Vec::new()
            };
            if let Some(transcript) = message["audioTranscript"].as_str() {
                wire_text = Cow::Owned(format!("{wire_text}\n\n{transcript}"));
            }
            if role == "assistant" && !images.is_empty() {
                return Err(TurnError::invalid("此 Rust 内核尚未接入助手图片历史续聊"));
            }
            if role == "assistant" {
                let calls =
                    serde_json::from_value::<Option<Vec<ToolCall>>>(message["ToolCalls"].clone())
                        .map_err(TurnError::internal)?
                        .unwrap_or_default();
                if !calls.is_empty() {
                    messages.push(Message::Calls {
                        text,
                        calls,
                        state: &message["providerState"],
                    });
                    continue;
                }
                if text.is_empty() {
                    continue;
                }
            }
            messages.push(Message::Text {
                role,
                text: wire_text,
                images,
            });
        }
    }
    if let Some(images) = previews.remove(&history.len()) {
        messages.push(tool_preview_message(images));
    }
    if current_id.is_none() {
        messages.push(Message::Text {
            role: "user",
            text: Cow::Borrowed(current),
            images: current_images,
        });
    }
    Ok(messages)
}

fn tool_preview_message(images: Vec<Image<'_>>) -> Message<'_> {
    Message::Text {
        role: "user",
        text: Cow::Borrowed(TOOL_PREVIEW_TEXT),
        images,
    }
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
pub(crate) type ActiveThread = Arc<dyn Fn(&str) -> bool + Send + Sync>;

pub(crate) fn context_tools(
    data_home: &Path,
    app_db: Option<&Path>,
    services: &Services<'_>,
    config: &Value,
    workdir: &str,
    session: &str,
) -> Vec<Value> {
    let policy = Policy::parse(config["approvalPolicy"].as_str().unwrap_or_default())
        .unwrap_or(Policy::OnWrite);
    let tools = session_tools(
        data_home,
        app_db,
        services,
        config,
        workdir,
        session,
        device_zone(None, None),
    );
    let code_enabled = services.desktop_chat_preferences
        .map_or(config["codeMode"] == true, |preferences| preferences.code_mode);
    if code_enabled {
        let mut visible = code_mode::Catalog::definitions();
        visible.push(context::archive_definition());
        return visible;
    }
    tool_definitions(
        &tools,
        services.user_input && policy != Policy::Never,
        services.schedules.is_some(),
        !services.external_text
            && !session.starts_with("c_")
            && configuration_available(services, config, policy),
        policy,
        vision::use_direct_images(config, &config["modelSeesImages"]),
        "",
    )
}

fn configuration_available(services: &Services<'_>, config: &Value, policy: Policy) -> bool {
    services.desktop_configuration
        && services.schedules.is_some()
        && config["enableAppConfig"] != false
        && policy != Policy::Never
}

fn session_tools(
    data_home: &Path,
    app_db: Option<&Path>,
    services: &Services<'_>,
    config: &Value,
    workdir: &str,
    session: &str,
    zone: jiff::tz::TimeZone,
) -> Tools {
    let mut tools = Tools::new(
        zone,
        workdir,
        data_home,
        app_db,
        services
            .attachments
            .map(|store| (store.clone(), session.into())),
        match services.skills {
            Some(store) => store.catalog(workdir, &config["skillDirs"]),
            None => skills::Catalog::configured(&config["skillDirs"]),
        },
        services.desktop_roles.as_ref().unwrap_or(&config["roles"]),
    )
    .with_mailbox(
        services
            .desktop_mail
            .and_then(mail::Desktop::mailbox)
            .or_else(|| {
                services
                    .mail
                    .filter(|_| config["enableEmail"] == true)
                    .and_then(mail::Settings::mailbox)
            }),
    )
    .with_host_attachments(services.mobile_workspace_media && config["enableAttachments"] == true)
    .with_protected_paths(services.protected_paths);
    if services.run_options.web_search == Some(false) {
        tools.disable_search();
    }
    if services.desktop_configuration && !services.external_text && !session.starts_with("c_") {
        tools = tools.with_external_files(data_home, app_db, services.protected_paths);
    }
    if !services.external_text && !session.starts_with("c_") {
        tools.browser = services.browser.filter(|host| host.enabled()).cloned();
        tools.computer = services.computer.filter(|host| host.enabled()).cloned();
    }
    tools
}

fn tool_definitions(
    tools: &Tools,
    user_input: bool,
    schedules: bool,
    desktop_configuration: bool,
    policy: Policy,
    direct_images: bool,
    request: &str,
) -> Vec<Value> {
    let mut definitions = tools.definitions(user_input);
    if let Some(host) = tools.browser.as_ref().filter(|host| host.enabled()) {
        definitions.extend(browser::definitions(
            policy != Policy::Never,
            host.supports_capture(),
            host.extension_selected(),
        ));
    }
    if policy != Policy::Never
        && let Some(host) = tools.computer.as_ref().filter(|host| host.enabled())
    {
        definitions.extend(desktop_task::route(host.tools(), request, direct_images));
    }
    definitions.push(tool_output::definition());
    definitions.push(context::archive_definition());
    if policy != Policy::Never {
        definitions.extend(tools.skill_tools.definitions());
        if tools.supports_commands() {
            definitions.push(command_tool::definition());
            definitions.extend(collaboration::definitions());
        }
    }
    if tools.mailbox.is_some() {
        definitions.extend(mail::definitions(
            tools.workspace().is_ok(),
            policy != Policy::Never,
        ));
    }
    definitions.extend(goal::definitions(policy != Policy::Never));
    if schedules {
        definitions.extend(schedule::definitions(policy != Policy::Never));
    }
    if desktop_configuration {
        definitions.extend(app_config::definitions(tools.app_db_path().is_some()));
    }
    definitions
}

impl Turn {
    pub(crate) fn time_limit(&self) -> Option<Duration> {
        self.budget.time_limit()
    }

    pub(crate) fn code_mode_enabled(&self) -> bool {
        self.code_mode && self.model.tools_enabled()
    }

    pub(crate) fn abandon(self) {
        let _ = finish(
            &self.data_home,
            &self.session_id,
            &self.turn_id,
            &[],
            Some("uncertain"),
        );
    }

    pub(crate) async fn run(
        self,
        mut stop: oneshot::Receiver<()>,
        notify: Notify,
        approval: Arc<TurnApproval>,
        mcp: Option<&mcp::Config>,
        active_thread: ActiveThread,
        questions: &Questions,
        configuration_runtime: &Runtime,
        transport_notify: Notify,
        attachments: Option<&MobileAttachments>,
        goal_clock: &goal::Clock,
        code_state: Option<code_mode::State>,
    ) -> Value {
        let Self {
            budget,
            scheduled,
            session_id,
            turn_id,
            data_home,
            model_name,
            mut model,
            mut checkpoint,
            user,
            tools,
            policy,
            command_sandbox,
            command_review_requests,
            vision,
            audio: audio_tokens,
            mobile_audio,
            references,
            user_input,
            desktop_configuration,
            mcp_servers,
            schedules,
            code_mode: _,
            external_text,
            external_tools,
            previous_office,
        } = self;
        let emit = |method: &str, extra: Value| {
            let mut params = extra;
            params["sessionId"] = json!(session_id);
            params["turnId"] = json!(turn_id);
            notify(json!({"jsonrpc":"2.0","method":method,"params":params}));
        };
        let turn_started = Instant::now();
        emit("turn/started", json!({}));
        let mut turn_tokens = Tokens::default();
        let mut has_goal = false;
        if model.tools_enabled()
            && let Ok(Some(goal)) = goal_clock.read(&data_home, &session_id)
        {
            has_goal = goal.status == "active";
            model.append_current_context(&goal.prompt());
        }
        let text = user["Shown"]["Text"]
            .as_str()
            .or_else(|| user["Content"].as_str());
        let mut user_item = json!({"id":user["ID"],"kind":"userMessage","text":text,"requestId":user["RequestID"],"at":user["At"]});
        if let Some(images) = user.get("Images") {
            user_item["images"] = images.clone();
        }
        if !references.is_empty() {
            user_item["references"] = json!(references);
        }
        emit("item/started", json!({"item":user_item}));
        emit("item/completed", json!({"item":user_item}));
        if let Some(reason) = budget.stopped() {
            let result = finish(&data_home, &session_id, &turn_id, &[], Some("completed"));
            let message = result
                .err()
                .map_or_else(|| reason.to_owned(), |e| e.to_string());
            return json!({"jsonrpc":"2.0","method":"turn/completed","params":{
                "sessionId":session_id,"turnId":turn_id,"error":message
            }});
        }
        if !audio_tokens.is_empty() {
            let at = Utc::now().timestamp_millis();
            let mut item = json!({"id":format!("audio_{}", Uuid::new_v4().simple()),"kind":"notice","text":"正在转写音频附件","startedAt":at});
            emit("item/started", json!({"item":item}));
            let result = tokio::select! {
                biased;
                _ = &mut stop => Err("已中断".into()),
                result = transcribe_attachments(tools.clone(), data_home.clone(), audio_tokens, mobile_audio) => result,
            };
            item["durationMs"] = json!(Utc::now().timestamp_millis().saturating_sub(at));
            match result.and_then(|transcript| {
                remember_media_context(
                    &data_home,
                    &session_id,
                    &user,
                    "audioTranscript",
                    &transcript,
                )
                .map_err(|_| "无法保存音频转写".to_owned())?;
                Ok(transcript)
            }) {
                Ok(transcript) => {
                    item["text"] = json!("已转写音频附件");
                    model.append_current_context(&transcript);
                    emit("item/completed", json!({"item":item}));
                }
                Err(error) => {
                    item["text"] = json!(error);
                    item["toolFailed"] = json!(true);
                    emit("item/completed", json!({"item":item}));
                    let result = finish(&data_home, &session_id, &turn_id, &[], Some("uncertain"));
                    let message = result
                        .err()
                        .map_or(error, |error| format!("保存会话失败：{error}"));
                    return json!({"jsonrpc":"2.0","method":"turn/completed","params":{
                        "sessionId":session_id,"turnId":turn_id,"error":message
                    }});
                }
            }
        }
        if let Some(vision) = vision {
            let stage_id = format!("vision_{}", Uuid::new_v4().simple());
            let at = Utc::now().timestamp_millis();
            let started = Instant::now();
            let goal_was_active = goal_clock.active();
            let mut tokens = TokenUsage::default();
            let mut item =
                json!({"id":stage_id,"kind":"notice","text":"正在理解图片","startedAt":at});
            emit("item/started", json!({"item":item}));
            let images = user["Images"]
                .as_array()
                .expect("a vision turn includes images");
            let result = tokio::select! {
                biased;
                _ = &mut stop => Err("已中断".into()),
                result = vision.describe(images, &mut tokens) => result,
            };
            let duration_ms = started.elapsed().as_millis() as i64;
            item["durationMs"] = json!(duration_ms);
            let exhausted = budget.charge(tokens, result.is_ok());
            if tokens.reported() {
                item["usage"] = json!(tokens.tokens());
                turn_tokens.add(tokens.tokens());
            }
            let usage_event = usage::Event {
                at,
                operation: usage::Operation::Model {
                    name: vision.model().into(),
                    tokens: tokens.tokens(),
                },
                duration_ms,
                failed: result.is_err(),
                detail: "vision".into(),
            };
            if let Err(error) =
                finish_accounted(&data_home, &session_id, &turn_id, &[], None, &[usage_event])
            {
                eprintln!("Failed to persist vision usage: {error}");
            }
            match result.and_then(|description| {
                if goal_was_active {
                    let goal = goal_clock
                        .account(&data_home, &session_id, tokens.budget_tokens(), true, true)
                        .map_err(|error| error.message)?;
                    if let Some(goal) = goal {
                        emit("session/workUpdated", json!({"goal":goal}));
                        if let Some(reason) = goal.limit_message() {
                            return Err(reason.into());
                        }
                    }
                }
                if let Some(reason) = exhausted {
                    return Err(reason.into());
                }
                remember_media_context(
                    &data_home,
                    &session_id,
                    &user,
                    "visionDescription",
                    &description,
                )
                .map_err(|_| "无法保存图片描述".to_owned())?;
                Ok(description)
            }) {
                Ok(description) => {
                    item["text"] = json!("已理解图片");
                    model.append_current_context(&description);
                    emit("item/completed", json!({"item":item}));
                }
                Err(error) => {
                    let message = if error == "已中断" {
                        error
                    } else {
                        format!("看图模型「{}」处理失败：{error}", vision.model())
                    };
                    item["text"] = json!(message);
                    item["toolFailed"] = json!(true);
                    emit("item/completed", json!({"item":item}));
                    let result = finish(&data_home, &session_id, &turn_id, &[], Some("uncertain"));
                    let message = result
                        .err()
                        .map_or(message, |error| format!("保存会话失败：{error}"));
                    return json!({"jsonrpc":"2.0","method":"turn/completed","params":{
                        "sessionId":session_id,"turnId":turn_id,"error":message
                    }});
                }
            }
        }
        let mounted = if let Some(config) = mcp.filter(|_| model.tools_enabled() && !external_text) {
            tokio::select! {
                biased;
                _ = &mut stop => None,
                mounted = config.mount_for(&session_id, &mcp_servers, Some(text.unwrap_or_default())) => Some(mounted),
            }
        } else {
            Some(Mounted::default())
        };
        let Some(mounted) = mounted else {
            let result = finish(&data_home, &session_id, &turn_id, &[], Some("uncertain"));
            let error = result
                .err()
                .map_or_else(|| "已中断".into(), |error| format!("保存会话失败：{error}"));
            return json!({"jsonrpc":"2.0","method":"turn/completed","params":{"sessionId":session_id,"turnId":turn_id,"error":error}});
        };
        let has_schedules = schedules.is_some();
        let direct_images = checkpoint.direct_images;
        let code_enabled = code_state.is_some();
        let native_discovery = !external_text && !code_enabled && model.tools_enabled();
        let update_mcp = |mounted: &Mounted, model: &mut ChatModel, tools: &Tools,
                          discovery: &mut Option<Discovery>| {
            let definitions =
                tool_definitions(tools, user_input, has_schedules, desktop_configuration, policy, direct_images, text.unwrap_or_default())
                    .into_iter()
                    .chain(mounted.definitions())
                    .collect::<Vec<_>>();
            let (definitions, folded, catalog) = if code_enabled {
                let catalog = code_mode::Catalog::new(definitions.into_iter()
                    .filter(|definition| definition["name"] != "context_archive").collect(),
                    |name| parallel_code_read(name, mounted, direct_images));
                let mut visible = code_mode::Catalog::definitions();
                visible.push(context::archive_definition());
                (visible, catalog.names(), Some(catalog))
            } else {
                (definitions, Vec::new(), None)
            };
            let names = definitions
                .iter()
                .filter_map(|tool| tool["name"].as_str())
                .collect::<Vec<_>>();
            emit(
                "session/toolsUpdated",
                json!({"tools":names,"mcpStatus":mounted.status,"foldedTools":folded}),
            );
            // Keep the host inventory complete. Only the provider sees a projection.
            if native_discovery {
                let next = Discovery::new(
                    definitions, text.unwrap_or_default(), has_goal, previous_office,
                    !references.is_empty(), discovery.as_ref(),
                );
                model.replace_tools(mounted.advertise(next.visible()));
                *discovery = Some(next);
            } else {
                model.replace_tools(mounted.advertise(definitions));
            }
            catalog
        };
        let mut discovery = None;
        let catalog = if !external_text && (mcp.is_some() || code_state.is_some() || native_discovery) {
            update_mcp(&mounted, &mut model, &tools, &mut discovery)
        } else {
            None
        };
        let attachments = attachments.filter(|_| tools.uses_host_attachments());
        let mut tool_context = ToolContext {
            budget: budget.clone(),
            discovery,
            command_credential: model.credential().map(str::to_owned),
            desktop_model: tools.computer.as_ref().and_then(|host|host.brain()).map(|_|model.command_review_client()),
            command_review_model: tools.supports_commands().then(|| model.command_review_client()),
            command_review_requests,
            command_runtime: configuration_runtime,
            transport_notify,
            command_sandbox,
            tools,
            mcp: mounted,
            policy,
            data_home: &data_home,
            session_id: &session_id,
            active_thread,
            questions: user_input.then_some(questions),
            configuration_runtime: desktop_configuration.then_some(configuration_runtime),
            direct_images,
            attachments,
            schedules,
            goal_clock,
            approval,
            notify: notify.clone(),
            code: catalog.zip(code_state).map(|(catalog, state)| CodeContext {
                catalog,
                state,
                cells: std::sync::Mutex::new(code_mode::Cells::default()),
            }),
        };
        let meter = |model: &ChatModel, tokens: Tokens, window: u64| {
            let goal_budget = goal_clock.read(&data_home, &session_id).ok().flatten()
                .filter(|goal| goal.status == "active" || goal.status == "budget_exhausted").map(|goal| goal.remaining_budget());
            let elapsed = turn_started.elapsed().as_millis() as u64;
            json!({"estimatedTokens":model.estimate(),"window":window,"usage":tokens,
                "elapsedMs":elapsed,"remainingBudget":budget.remaining(goal_budget)})
        };
        let mut sequence = 0;
        let mut reply_bytes = 0;
        let mut final_result = Ok(());
        let mut error_code = None;
        let mut last_revision = None;
        let mut stalls = 0;
        let mut compactions = limits::Compaction::default();
        let mut agent_mail = Vec::<String>::new();
        // Provider usage covers the previous sample only. Count newly appended
        // input even when the local tokenizer underestimates the older history.
        let mut sampled_estimate = model
            .estimate()
            .saturating_sub(model.latest_input_estimate());
        let mut focused_mcp = false;
        let mut checkpoints_enabled = false;
        let mut reminder = CheckpointReminder::default();
        let local_window = context::auto::local_window(checkpoint.window);
        let mut progress = limits::Progress::default();
        let mut round_number = 0_u64;
        let fixed_limit = limits::sample_limit(external_text, scheduled);
        loop {
            round_number += 1;
            if let Some(reason) = budget.stopped() {
                final_result = finish(&data_home, &session_id, &turn_id, &[], Some("completed"))
                    .map_err(|e| e.to_string()).and(Err(reason.into()));
                break;
            }
            if round_number > 1 {
                let refreshed = tokio::select! {
                    biased;
                    _ = &mut stop => {
                        final_result = finish(&data_home, &session_id, &turn_id, &[], Some("uncertain"))
                            .map_err(|error| format!("保存会话失败：{error}"))
                            .and(Err("已中断".into()));
                        break;
                    }
                    refreshed = tool_context.mcp.refresh() => refreshed,
                };
                if refreshed {
                    let catalog = update_mcp(&tool_context.mcp, &mut model, &tool_context.tools, &mut tool_context.discovery);
                    if let Some((code, catalog)) = tool_context.code.as_mut().zip(catalog) {
                        code.catalog = catalog;
                    }
                }
            }
            let hub = &configuration_runtime.collaboration;
            let mut estimated = model.estimate();
            // Avoid carrying the expanded schema on short, single-step requests.
            checkpoints_enabled |= round_number >= 3 || goal_clock.active()
                || estimated.max(checkpoint.previous_input) >= 8192.min(local_window.saturating_mul(3) / 4);
            if !external_text && checkpoints_enabled && model.enable_checkpoints() {
                estimated = model.estimate();
            }
            let load = estimated.max(checkpoint.previous_input.saturating_add(
                estimated.saturating_sub(sampled_estimate)));
            // Best effort. Failure to retain or encode leaves the original request intact.
            if !external_text && model.tools_enabled()
                && let Ok(Some(body)) = context::auto::project(
                    &data_home, &session_id, load, checkpoint.window,
                    |db, history| {
                        let goal = goal::read_from(db, &session_id).map_err(|e| e.message)?;
                        checkpoint.project_history(&model, goal, &user, history)
                    },
                )
            {
                model.install_checkpoint(body);
                for text in &agent_mail {
                    model.append_agent_mail(text);
                }
                let reduced = model.estimate();
                checkpoint.previous_input = load.saturating_sub(estimated.saturating_sub(reduced));
                sampled_estimate = reduced;
                estimated = reduced;
            }
            let estimated = estimated.saturating_add(hub.pending_tokens(&session_id));
            if !external_text
                && compactions.ready(model.estimate())
                && checkpoint.due(estimated, estimated.saturating_sub(sampled_estimate))
            {
                let before = model.estimate();
                match checkpoint
                    .compact(
                        &mut model,
                        &turn_id,
                        &user,
                        &tool_context,
                        &mut stop,
                        &mut turn_tokens,
                    )
                    .await
                {
                    Ok(item) => {
                        if let Some(item) = item {
                            emit("item/completed", json!({"item":item}));
                        }
                        if let Err(reason) = compactions.record(before, model.estimate()) {
                            final_result = finish(&data_home, &session_id, &turn_id, &[], Some("completed"))
                                .map_err(|error| error.to_string()).and(Err(reason));
                            break;
                        }
                    }
                    Err(error) => {
                        let state = if budget.stopped().is_some() { "completed" } else { "uncertain" };
                        final_result =
                            finish(&data_home, &session_id, &turn_id, &[], Some(state))
                                .map_err(|error| format!("保存会话失败：{error}"))
                                .and(Err(error));
                        break;
                    }
                }
            }
            let mail_start = agent_mail.len();
            append_pending_mail(&mut model, hub, &session_id, &mut agent_mail);
            sequence += 1;
            let goal_was_active = goal_clock.active();
            let mut status = (!external_text).then(|| meter(&model, turn_tokens, checkpoint.window));
            if let Some(status) = &status {
                emit("turn/runtime", status.clone());
            }
            if let Some(status) = &mut status
                && model.tools_enabled() && !focused_mcp
                && reminder.due(status["estimatedTokens"].as_u64().unwrap_or_default()
                    .max(checkpoint.previous_input), local_window)
            {
                model.enable_checkpoints();
                status["checkpointSuggested"] = json!(true);
            }
            if let Some(status) = &mut status
                && scheduled && round_number >= SCHEDULED_TOOL_ROUNDS
            {
                status["toolRoundsLeft"] = json!((SCHEDULED_TOOL_ROUNDS + 1).saturating_sub(round_number));
            }
            let model_status = status.as_ref().filter(|state| {
                let estimate = state["estimatedTokens"].as_u64().unwrap_or_default();
                model.tools_enabled() && (budget.enabled() || state["toolRoundsLeft"].is_number() || state["checkpointSuggested"] == true || goal_was_active || round_number % 5 == 0
                    || (checkpoint.window > 0 && estimate >= checkpoint.window.saturating_mul(7) / 10))
            });
            let mut stopped_by_policy = false;
            let mut retries = 0;
            let mut recovered_context = false;
            let mut attempt = SamplingAttempt::start(&model_name, sequence, round_number, &emit);
            let result = loop {
                if let Some(reason) = budget.stopped() {
                    stopped_by_policy = true;
                    break Err(reason.into());
                }
                sampled_estimate = model.estimate();
                let result = tokio::select! {
                    biased;
                    _ = &mut stop => Err("已中断".into()),
                    result = model.stream_with_runtime(model_status, &mut attempt.usage, |event| {
                        let delta = match event {
                            StreamDelta::Text(text) => text,
                            StreamDelta::ReasoningSummary(text) => {
                                let remaining = MAX_REASONING_SUMMARY_BYTES - attempt.reasoning_summary.len();
                                let text = &text[..text.floor_char_boundary(remaining)];
                                if !text.is_empty() {
                                    attempt.reasoning_summary.push_str(text);
                                    emit("item/delta", json!({"itemId":attempt.item["id"],"delta":text}));
                                }
                                return;
                            }
                        };
                        if reply_bytes + delta.len() > MAX_REPLY_BYTES { attempt.oversized = true; }
                        if attempt.oversized { return; }
                        if attempt.output.is_empty() {
                            emit("item/started", json!({"item":{"id":attempt.id,"kind":"agentMessage","at":attempt.at}}));
                        }
                        reply_bytes += delta.len();
                        attempt.output.push_str(delta);
                        emit("item/delta", json!({"itemId":attempt.id,"delta":delta}));
                    }) => result
                };
                budget.charge(attempt.usage, result.is_ok());
                attempt.duration_ms = attempt.started.elapsed().as_millis() as i64;
                let Err(error) = result else {
                    break result;
                };
                if attempt.oversized {
                    break Err(error);
                }
                let compact = !external_text
                    && attempt.output.is_empty()
                    && !recovered_context
                    && error.is_context();
                let delay = if retries < MAX_MODEL_RETRIES {
                    retry_delay(&error, retries + 1)
                } else {
                    None
                };
                if !compact && delay.is_none() {
                    break Err(error);
                }
                if let Some(reason) = budget.stopped() {
                    stopped_by_policy = true;
                    break Err(reason.into());
                }
                if goal_was_active && let Some(tokens) = attempt.usage.budget_tokens() {
                    attempt.charged = true;
                    match goal_clock.account(&data_home, &session_id, Some(tokens), false, true) {
                        Ok(goal) => {
                            if let Some(reason) = goal.as_ref().and_then(goal::Goal::limit_message)
                            {
                                break Err(reason.into());
                            }
                        }
                        Err(error) => break Err(error.message.into()),
                    }
                }

                if compact {
                    let before = model.estimate();
                    match checkpoint
                        .compact(
                            &mut model,
                            &turn_id,
                            &user,
                            &tool_context,
                            &mut stop,
                            &mut turn_tokens,
                        )
                        .await
                    {
                        Ok(Some(item)) => {
                            recovered_context = true;
                            if let Err(reason) = compactions.record(before, model.estimate()) {
                                emit("item/completed", json!({"item":item}));
                                stopped_by_policy = true;
                                break Err(reason.into());
                            }
                            for text in &agent_mail[mail_start..] {
                                model.append_agent_mail(text);
                            }
                            append_pending_mail(&mut model, hub, &session_id, &mut agent_mail);
                            emit("item/completed", json!({"item":item}));
                        }
                        Ok(None) => break Err(error),
                        Err(error) => break Err(error.into()),
                    }
                } else if let Some(delay) = delay {
                    retries += 1;
                    attempt.complete(true, &emit);
                    emit(
                        "item/completed",
                        json!({"item":retry_notice(delay, retries)}),
                    );
                    if !wait_to_retry(&mut stop, delay).await {
                        break Err("已中断".into());
                    }
                }

                attempt.complete(true, &emit);
                let failed = attempt.accounting(&model_name, true);
                if let Err(error) =
                    finish_accounted(&data_home, &session_id, &turn_id, &[], None, &[failed])
                {
                    break Err(format!("保存会话失败：{error}").into());
                }
                turn_tokens.add(attempt.usage.tokens());
                sequence += 1;
                attempt = SamplingAttempt::start(&model_name, sequence, round_number, &emit);
            };
            // The reduced tool list applies only to the sample directly after a
            // single MCP search. Restore it before handling the next action.
            if std::mem::take(&mut focused_mcp) && let Some(index) = &tool_context.discovery {
                model.replace_tools(tool_context.mcp.advertise(index.visible()));
            }
            error_code = result.as_ref().err().and_then(ModelError::code);
            let result = result.map_err(String::from);
            let model_usage = attempt.usage;
            let oversized = attempt.oversized;
            checkpoint.previous_input = if result.is_ok() && !oversized {
                model_usage.tokens().input_tokens.max(0) as u64
            } else {
                0
            };
            if let Err(error) = context::save_input(
                &data_home,
                &session_id,
                &checkpoint.configured_model,
                &checkpoint.effective_model,
                checkpoint.previous_input,
            ) {
                eprintln!("Failed to store context usage: {}", error.message);
            }
            let result = if oversized {
                Err("模型回复超过大小限制".into())
            } else {
                result
            };
            let goal = if goal_was_active {
                goal_clock.account(
                    &data_home,
                    &session_id,
                    if attempt.charged {
                        None
                    } else {
                        model_usage.budget_tokens()
                    },
                    result.is_ok(),
                    true,
                )
            } else if goal_clock.active() {
                goal_clock.read(&data_home, &session_id)
            } else {
                Ok(None)
            };
            if let Ok(Some(goal)) = &goal {
                emit("session/workUpdated", json!({"goal":goal}));
            }
            let limit = goal
                .as_ref()
                .ok()
                .and_then(|current| current.as_ref())
                .filter(|_| goal_was_active)
                .and_then(goal::Goal::limit_message);
            let limit_reached = result.is_ok() && limit.is_some();
            let result = result.and_then(|round| {
                goal.as_ref().map_err(|error| error.message.clone())?;
                if let Some(reason) = limit {
                    return Err(reason.into());
                }
                if external_text
                    && round
                        .calls
                        .iter()
                        .any(|call| !external_tools.contains(&call.name))
                {
                    return Err("外部会话无法执行此工具".into());
                }
                let active_goal = goal
                    .as_ref()
                    .ok()
                    .and_then(|goal| goal.as_ref())
                    .is_some_and(|goal| goal.status == "active" && model.tools_enabled());
                let limit = fixed_limit.or(active_goal.then_some(GOAL_CHECKPOINT_SAMPLES));
                if !round.calls.is_empty() {
                    if let Some(reason) = budget.stopped() {
                        stopped_by_policy = true;
                        return Err(reason.into());
                    }
                    if let Some(limit) = limit.filter(|&limit| round_number >= limit) {
                        stopped_by_policy = true;
                        return Err(format!("本次已达到 {} 轮工具调用上限，最后一批请求未执行。", limit - 1));
                    }
                }
                Ok(round)
            });
            turn_tokens.add(model_usage.tokens());
            let mut accounting = vec![attempt.accounting(&model_name, result.is_err())];
            let output = &attempt.output;
            let mut assistant =
                json!({"ID":attempt.id,"Role":"assistant","Content":output,"At":attempt.at});
            if let Ok(round) = &result {
                if !round.calls.is_empty() {
                    attempt.item["toolCalls"] = json!(round.calls.len());
                    assistant["ToolCalls"] = json!(round.calls);
                }
                if let Some(state) = model.state(round) {
                    assistant["providerState"] = state;
                }
            }
            attempt.complete(result.is_err(), &emit);
            assistant["sampling"] = attempt.item.clone();
            let output = &attempt.output;
            let mut records = Vec::new();
            if !output.is_empty()
                || !attempt.reasoning_summary.is_empty()
                || assistant.get("ToolCalls").is_some()
            {
                records.push(assistant);
            }

            if let Ok(round) = &result
                && !round.calls.is_empty()
            {
                let mut outputs = Vec::with_capacity(round.calls.len());
                let mut fingerprints = Vec::with_capacity(round.calls.len());
                let mut previews = Vec::new();
                let mut interrupted = false;
                let mut context_changed = false;
                let mut activated = Vec::new();
                let mut all_failed = true;
                tool_context.mcp.begin_sample();
                for call in &round.calls {
                    // Preserve a matching tool result for skipped calls in a multi-call batch.
                    let mut skipped = budget.stopped().is_some();
                    if !skipped && !interrupted && tool_context.mcp.has_pending() && (call.name != "exec" || tool_context.code.is_some()) {
                        let fallback = call.name == "tool_search"
                            && serde_json::from_str::<Value>(&call.arguments).ok().is_some_and(|input| {
                                let query = input["query"].as_str().unwrap_or("").trim();
                                !query.is_empty() && query.len() <= 512
                                    && !tool_context.code.as_ref().is_some_and(|c| c.catalog.has_match(query))
                                    && !tool_context.discovery.as_ref().is_some_and(|d|
                                        d.has_match(query) || d.lookup("tool_search", &input).is_ok_and(|hits| !hits.is_empty()))
                            });
                        let changed = tokio::select! {
                            biased;
                            _ = &mut stop => { interrupted = true; false }
                            changed = tool_context.mcp.resolve(&call.name, &call.arguments, fallback) => changed,
                        };
                        if changed {
                            let catalog = update_mcp(&tool_context.mcp, &mut model, &tool_context.tools, &mut tool_context.discovery);
                            if let Some((code, catalog)) = tool_context.code.as_mut().zip(catalog) {
                                code.catalog = catalog;
                            }
                        }
                    }
                    let tool = run_tool(
                        call,
                        &tool_context,
                        &mut stop,
                        if skipped { &mut skipped } else { &mut interrupted },
                        &mut sequence,
                        &emit,
                        false,
                    )
                    .await;
                    activated.extend(tool.activate);
                    context_changed |= tool.context_changed;
                    all_failed &= tool.record["sampling"]["toolFailed"] == true;
                    records.push(tool.record);
                    fingerprints.push(tool.fingerprint);
                    outputs.push(tool.output);
                    accounting.extend(tool.usage);
                    accounting.extend(tool.child_usage);
                    turn_tokens.add(tool.extra_tokens);
                    if previews.len() < 2 {
                        previews.extend(tool.previews.into_iter().take(2 - previews.len()));
                    }
                }
                let tools_changed = !activated.is_empty()
                    && tool_context
                        .discovery
                        .as_mut()
                        .is_some_and(|index| index.activate(activated.clone()));
                let pause = if interrupted {
                    Some("已中断")
                } else if let Some(reason) = budget.stopped() {
                    Some(reason)
                } else if !tools_changed {
                    progress.observe(&round.calls, &fingerprints, all_failed)
                } else {
                    progress = limits::Progress::default();
                    None
                };
                // A deliberate pause after all results were stored is safe to resume.
                let state = pause.map(|_| if interrupted { "uncertain" } else { "completed" });
                final_result = finish_accounted(
                    &data_home,
                    &session_id,
                    &turn_id,
                    &records,
                    state,
                    &accounting,
                )
                .map_err(|error| format!("保存会话失败：{error}"));
                if final_result.is_err() {
                    break;
                }
                if let Some(reason) = pause {
                    final_result = Err(reason.into());
                    break;
                }
                if !activated.is_empty()
                    && let Some(index) = &mut tool_context.discovery
                {
                    focused_mcp = round.calls.len() == 1 && !goal_was_active
                        && activated.iter().all(|name| name.starts_with("mcp__"));
                    if focused_mcp {
                        model.replace_tools(index.for_mcp_call(&activated));
                    } else if tools_changed {
                        model.replace_tools(tool_context.mcp.advertise(index.visible()));
                    }
                }
                if context_changed {
                    match checkpoint.project_context(&model, &tool_context, &user) {
                        Ok(body) => {
                            model.install_checkpoint(body);
                            checkpoint.previous_input = 0;
                            for text in &agent_mail {
                                model.append_agent_mail(text);
                            }
                        }
                        Err(error) => {
                            final_result = finish(&data_home, &session_id, &turn_id, &[], Some("uncertain"))
                                .map_err(|err| err.to_string()).and(Err(error));
                            break;
                        }
                    }
                } else {
                    model.follow_tools(output, round, &outputs);
                    for preview in previews {
                        model.attach_generated_preview(&preview);
                    }
                }
                continue;
            }

            if let Ok(round) = &result
                && model.tools_enabled()
                && let Ok(Some(goal)) = goal
                && goal.status == "active"
            {
                stalls = if last_revision == Some(goal.revision) {
                    stalls + 1
                } else {
                    0
                };
                last_revision = Some(goal.revision);
                if stalls >= 2 || round_number >= fixed_limit.unwrap_or(GOAL_CHECKPOINT_SAMPLES) {
                    match goal_clock.block(&data_home, &session_id, goal.revision) {
                        Ok(goal) => emit("session/workUpdated", json!({"goal":goal})),
                        Err(error) => final_result = Err(error.message),
                    }
                } else {
                    final_result = finish_accounted(
                        &data_home,
                        &session_id,
                        &turn_id,
                        &records,
                        None,
                        &accounting,
                    )
                    .map_err(|error| format!("保存会话失败：{error}"));
                    if final_result.is_err() {
                        break;
                    }
                    model.follow_goal(output, round, &goal.prompt());
                    continue;
                }
            }
            if let Some(code) = tool_context.code.as_mut()
                && code.finish().await > 0
                && result.is_ok()
                && final_result.is_ok()
            {
                final_result = Err(UNCOLLECTED_CODE_CELLS.into());
            }
            let state = if (result.is_ok() || limit_reached || stopped_by_policy) && final_result.is_ok() {
                "completed"
            } else {
                "uncertain"
            };
            final_result = finish_accounted(
                &data_home,
                &session_id,
                &turn_id,
                &records,
                Some(state),
                &accounting,
            )
            .map_err(|error| format!("保存会话失败：{error}"))
            .and(final_result)
            .and(result.map(|_| ()));
            break;
        }
        // Error and interruption paths may exit before writing the final sampling checkpoint.
        if let Some(code) = tool_context.code.as_mut() {
            code.finish().await;
        }
        if !external_text {
            emit("turn/runtime", meter(&model, turn_tokens, checkpoint.window));
        }
        let mut params = json!({"sessionId":session_id,"turnId":turn_id,"usage":turn_tokens});
        if let Err(error) = final_result {
            params["error"] = json!(error);
            if let Some(code) = error_code {
                params["errorCode"] = json!(code);
            }
        }
        json!({"jsonrpc":"2.0","method":"turn/completed","params":params})
    }
}

struct SamplingAttempt {
    id: String,
    at: i64,
    started: Instant,
    duration_ms: i64,
    usage: TokenUsage,
    output: String,
    reasoning_summary: String,
    item: Value,
    oversized: bool,
    charged: bool,
    closed: bool,
}

impl SamplingAttempt {
    fn start(model: &str, sequence: u64, round: u64, emit: &impl Fn(&str, Value)) -> Self {
        let at = Utc::now().timestamp_millis();
        let item = json!({"id":format!("llm_{}", Uuid::new_v4().simple()),"kind":"llm","model":model,
            "summary":model,"seq":sequence,"round":round,"startedAt":at});
        emit("item/started", json!({"item":item}));
        Self {
            id: format!("msg_{}", Uuid::new_v4().simple()),
            at,
            started: Instant::now(),
            duration_ms: 0,
            usage: TokenUsage::default(),
            output: String::new(),
            reasoning_summary: String::new(),
            item,
            oversized: false,
            charged: false,
            closed: false,
        }
    }

    fn complete(&mut self, failed: bool, emit: &impl Fn(&str, Value)) {
        if self.closed {
            return;
        }
        self.closed = true;
        self.item["durationMs"] = json!(self.duration_ms);
        if !self.reasoning_summary.is_empty() {
            self.item["text"] = json!(self.reasoning_summary);
            self.item["reasoningSummary"] = json!(true);
        }
        if self.usage.reported() {
            self.item["usage"] = json!(self.usage.tokens());
        }
        if failed {
            self.item["toolFailed"] = json!(true);
        }
        emit("item/completed", json!({"item":self.item}));
        if !self.output.is_empty() {
            emit(
                "item/completed",
                json!({"item":{"id":self.id,"kind":"agentMessage","text":self.output,"at":self.at}}),
            );
        }
    }

    fn accounting(&self, model: &str, failed: bool) -> usage::Event {
        usage::Event {
            at: self.at,
            operation: usage::Operation::Model {
                name: model.into(),
                tokens: self.usage.tokens(),
            },
            duration_ms: self.duration_ms,
            failed,
            detail: String::new(),
        }
    }
}

fn retry_delay(error: &ModelError, attempt: u32) -> Option<Duration> {
    let requested = error.retry_after()?;
    let base_ms = 1000u64 << (attempt - 1);
    let random = u64::from(Uuid::new_v4().as_bytes()[0]);
    let jitter = random * (base_ms / 4) / 256;
    Some(requested.max(Duration::from_millis(base_ms - base_ms / 8 + jitter)))
}

fn retry_notice(delay: Duration, attempt: u32) -> Value {
    let seconds = delay.as_millis().div_ceil(1000);
    json!({"id":format!("notice_{}", Uuid::new_v4().simple()),"kind":"notice",
        "text":format!("模型请求暂时失败，将在 {seconds} 秒后重试（{attempt}/{MAX_MODEL_RETRIES}）。"),
        "at":Utc::now().timestamp_millis()})
}

async fn wait_to_retry(stop: &mut oneshot::Receiver<()>, delay: Duration) -> bool {
    tokio::select! {
        biased;
        _ = stop => false,
        _ = tokio::time::sleep(delay) => true,
    }
}

struct ToolResult {
    fingerprint: u64,
    activate: Vec<String>,
    record: Value,
    output: String,
    retained: Option<String>,
    previews: Vec<String>,
    usage: Option<usage::Event>,
    child_usage: Vec<usage::Event>,
    extra_tokens: Tokens,
    context_changed: bool,
}

async fn run_tool(
    call: &ToolCall,
    context: &ToolContext<'_>,
    stop: &mut oneshot::Receiver<()>,
    interrupted: &mut bool,
    sequence: &mut u64,
    emit: &(dyn Fn(&str, Value) + Sync),
    nested: bool,
) -> ToolResult {
    *sequence += 1;
    let seq = *sequence;
    let id = format!("tool_{}", Uuid::new_v4().simple());
    let started_at = Utc::now().timestamp_millis();
    let clock = Instant::now();
    let mut item = json!({"id":id,"kind":"toolCall","callId":call.id,"toolName":call.name,"toolArgs":call.arguments,"seq":seq,"startedAt":started_at});
    emit("item/started", json!({"item":item}));
    if !*interrupted && !matches!(stop.try_recv(), Err(oneshot::error::TryRecvError::Empty)) {
        *interrupted = true;
    }
    let attempted = !*interrupted;
    let mut outcome = None;
    let mut evidence = CodeEvidence::default();
    let mut activate = Vec::new();
    let mut complete_output = true;
    let mut context_changed = false;
    let result = if *interrupted {
        Err("已中断".into())
    } else if let Some(reason) = context.budget.stopped() {
        Err(reason.to_string())
    } else if context.mcp.stale(&call.name) {
        Err("MCP 工具声明已更新或不可用，请根据最新目录重新选择工具".into())
    } else if !nested && call.name == "context_archive" {
        context::archive(context.data_home, context.session_id, &call.arguments)
            .map(|(output, changed)| { context_changed = changed; output })
    } else if call.name == "read_tool_output" {
        let data_home = context.data_home.to_owned();
        let session = context.session_id.to_owned();
        let arguments = call.arguments.clone();
        let mut job = tokio::task::spawn_blocking(move || {
            tool_output::read(&data_home, &session, &arguments)
        });
        tokio::select! {
            biased;
            _ = &mut *stop => {
                job.abort();
                *interrupted = true;
                Err("已中断".into())
            }
            result = &mut job => result.unwrap_or_else(|_| Err("无法读取已保留的输出".into())),
        }
    } else if !nested && matches!(call.name.as_str(), "tool_search" | "tool_describe") {
        serde_json::from_str::<Value>(&call.arguments)
            .map_err(|_| "无效的工具查询参数".to_owned())
            .and_then(|input| {
                if let Some(code) = &context.code {
                    code.catalog.discover(&call.name, &input).ok_or("未知的工具查询")?
                } else if let Some(index) = &context.discovery {
                    activate = index.lookup(&call.name, &input)?;
                    Ok(json!({"loaded":activate}).to_string())
                } else {
                    Err("当前会话不支持工具查询".into())
                }
            })
    } else if !nested && context.code.is_some() {
        if let Some(title) = code_title(call) {
            item["title"] = json!(title);
        }
        let child_emit = |method: &str, mut params: Value| {
            if let Some(item) = params.get_mut("item") {
                item["parentId"] = json!(id);
            }
            emit(method, params);
        };
        run_code(
            call,
            context,
            stop,
            interrupted,
            sequence,
            &child_emit,
            &mut evidence,
        )
        .await
    } else if matches!(
        call.name.as_str(),
        "create_goal" | "get_goal" | "update_goal"
    ) {
        match context.goal_tool(call, stop).await {
            Ok(goal) => {
                if call.name != "get_goal" {
                    emit("session/workUpdated", json!({"goal":goal}));
                }
                Ok(json!(goal).to_string())
            }
            Err(ToolError::Canceled) => {
                outcome = Some("canceled");
                *interrupted = true;
                Err("已中断".into())
            }
            Err(ToolError::Declined) => {
                outcome = Some("declined");
                Err("用户拒绝了这次操作".into())
            }
            Err(ToolError::Failed(error)) => Err(error),
        }
    } else if matches!(
        call.name.as_str(),
        "schedule_create" | "schedule_delete" | "schedule_list" | "schedule_report"
    ) {
        match context.schedule_tool(call, stop).await {
            Ok(text) => Ok(text),
            Err(ToolError::Canceled) => {
                outcome = Some("canceled");
                *interrupted = true;
                Err("已中断".into())
            }
            Err(ToolError::Declined) => {
                outcome = Some("declined");
                Err("用户拒绝了这次操作".into())
            }
            Err(ToolError::Failed(error)) => Err(error),
        }
    } else if matches!(call.name.as_str(), "app_config_list" | "app_configure") {
        match context.configure_app(call, stop).await {
            Ok(text) => Ok(text),
            Err(ToolError::Canceled) => {
                outcome = Some("canceled");
                *interrupted = true;
                Err("已中断".into())
            }
            Err(ToolError::Declined) => unreachable!("configuration cancellation returns a receipt"),
            Err(ToolError::Failed(error)) => Err(error),
        }
    } else if call.name == "ask_user" {
        match context.ask_user(&call.arguments, stop).await {
            Ok(text) => Ok(text),
            Err(ToolError::Canceled) => {
                outcome = Some("canceled");
                *interrupted = true;
                Err("已中断".into())
            }
            Err(ToolError::Failed(error)) => Err(error),
            Err(ToolError::Declined) => unreachable!("a question does not need approval"),
        }
    } else if matches!(
        call.name.as_str(),
        "write_file" | "edit_file" | "write_docx" | "edit_docx" | "write_xlsx" | "write_pptx"
    ) {
        match context.write(call, stop).await {
            Ok((text, path)) => {
                evidence.artifacts.push(path);
                Ok(text)
            }
            Err(ToolError::Declined) => {
                outcome = Some("declined");
                Err("用户拒绝了这次操作".into())
            }
            Err(ToolError::Canceled) => {
                outcome = Some("canceled");
                *interrupted = true;
                Err("已中断".into())
            }
            Err(ToolError::Failed(error)) => Err(error),
        }
    } else if call.name == "view_image" {
        match context
            .view_workspace_image(&call.arguments, &mut evidence, stop)
            .await
        {
            Ok(text) => Ok(text),
            Err(ToolError::Canceled) => {
                outcome = Some("canceled");
                *interrupted = true;
                Err("已中断".into())
            }
            Err(ToolError::Failed(error)) => Err(error),
            Err(ToolError::Declined) => {
                unreachable!("workspace image reads do not request approval")
            }
        }
    } else if call.name == "generate_image" {
        match context.generate_image(&call.arguments, stop).await {
            Ok((path, image)) => {
                let text = format!("已生成并保存到 {path}。");
                evidence.artifacts.push(path);
                evidence.previews.extend(image);
                Ok(text)
            }
            Err(ToolError::Declined) => {
                outcome = Some("declined");
                Err("用户拒绝了这次操作".into())
            }
            Err(ToolError::Canceled) => {
                outcome = Some("canceled");
                *interrupted = true;
                Err("已中断，已发出的画图请求可能已经产生费用".into())
            }
            Err(ToolError::Failed(error)) => Err(error),
        }
    } else if matches!(call.name.as_str(), "speak" | "transcribe_audio") {
        match context.run_audio(call, stop).await {
            Ok((text, path)) => {
                evidence.artifacts.extend(path);
                Ok(text)
            }
            Err(ToolError::Declined) => {
                outcome = Some("declined");
                Err("用户拒绝了这次操作".into())
            }
            Err(ToolError::Canceled) => {
                outcome = Some("canceled");
                *interrupted = true;
                Err("语音请求已中断".into())
            }
            Err(ToolError::Failed(error)) => Err(error),
        }
    } else if call.name == "remember" {
        match context.remember(&call.arguments, stop).await {
            Ok(text) => Ok(text),
            Err(ToolError::Declined) => {
                outcome = Some("declined");
                Err("用户拒绝了这次操作".into())
            }
            Err(ToolError::Canceled) => {
                outcome = Some("canceled");
                *interrupted = true;
                Err("已中断".into())
            }
            Err(ToolError::Failed(error)) => Err(error),
        }
    } else if let Some(action) = browser::parse(&call.name, &call.arguments)
        && context.tools.browser.is_some()
    {
        match context.run_browser(action, &mut evidence, stop).await {
            Ok(text) => Ok(text),
            Err(ToolError::Declined) => {
                outcome = Some("declined");
                Err("用户拒绝了浏览器操作".into())
            }
            Err(ToolError::Canceled) => {
                outcome = Some("canceled");
                *interrupted = true;
                Err("已中断浏览器操作".into())
            }
            Err(ToolError::Failed(error)) => Err(error),
        }
    } else if let Some(host) = &context.tools.computer
        && let Some(action) = host.parse(&call.name, &call.arguments)
    {
        let controlling = action.as_ref().is_ok_and(|action| {
            action.execution_phase() == computer::ActivityPhase::Controlling
        });
        match context
            .run_computer(host, action, &mut evidence, stop)
            .await
        {
            Ok(text) => Ok(text),
            Err(ToolError::Declined) => {
                outcome = Some("declined");
                Err(if controlling { "用户拒绝操作电脑窗口" } else { "用户拒绝读取电脑状态" }.into())
            }
            Err(ToolError::Canceled) => {
                outcome = Some("canceled");
                *interrupted = true;
                Err(if controlling { "电脑窗口操作已停止" } else { "已停止读取电脑状态" }.into())
            }
            Err(ToolError::Failed(error)) => Err(error),
        }
    } else if call.name == "web_search" {
        tokio::select! {
            biased;
            _ = &mut *stop => {
                outcome = Some("canceled");
                *interrupted = true;
                Err("已中断".into())
            }
            result = context.tools.search_web(&call.arguments) => result,
        }
    } else if mail::is_tool(&call.name) {
        match context.mail_tool(&call.name, &call.arguments, stop).await {
            Ok((text, path)) => {
                evidence.artifacts.extend(path);
                Ok(text)
            }
            Err(ToolError::Declined) => {
                outcome = Some("declined");
                Err("用户拒绝了这次操作".into())
            }
            Err(ToolError::Canceled) => {
                outcome = Some("canceled");
                *interrupted = true;
                Err("邮件操作已中断。若已发起发送，请先核对结果。".into())
            }
            Err(ToolError::Failed(error)) => Err(error),
        }
    } else if call.name == "read_attachment"
        && let Some(attachments) = context.attachments
    {
        match attachments
            .read(
                context.session_id,
                &context.approval.turn,
                &call.arguments,
                stop,
                &*context.notify,
            )
            .await
        {
            Ok(result) => result,
            Err(WaitError::Stopped) => {
                *interrupted = true;
                outcome = Some("canceled");
                Err("已中断".into())
            }
            Err(WaitError::TimedOut) => Err("手机端附件读取超时".into()),
            Err(WaitError::Unavailable) => Err("手机端无法读取此附件".into()),
        }
    } else if matches!(call.name.as_str(), "list_threads" | "read_thread") {
        let active = context.active_thread.clone();
        let home = context.data_home.to_owned();
        let session = context.session_id.to_owned();
        let name = call.name.clone();
        let arguments = call.arguments.clone();
        let mut job = tokio::task::spawn_blocking(move || {
            thread::execute(&home, &session, &name, &arguments, |id| active(id))
        });
        tokio::select! {
            biased;
            _ = &mut *stop => {
                job.abort();
                *interrupted = true;
                Err("已中断".into())
            }
            result = &mut job => result.unwrap_or_else(|_| Err("无法读取会话".into())),
        }
    } else if collaboration::matches(&call.name) {
        match context.collaboration_tool(call, stop).await {
            Ok(output) => Ok(output.to_string()),
            Err(ToolError::Canceled) => {
                outcome = Some("canceled");
                *interrupted = true;
                Err("已中断".into())
            }
            Err(ToolError::Declined) => Err("当前会话不支持子 Agent".into()),
            Err(ToolError::Failed(error)) => Err(error),
        }
    } else if call.name == "run_command" {
        match context.run_command(&call.arguments, &mut evidence, stop, emit).await {
            Ok(output) => {
                complete_output = output.complete;
                if let Some(code) = output.exit_code {
                    item["exitCode"] = json!(code);
                }
                if output.timed_out {
                    Err(output.text)
                } else {
                    Ok(output.text)
                }
            }
            Err(ToolError::Declined) => {
                outcome = Some("declined");
                Err("用户拒绝了这次操作".into())
            }
            Err(ToolError::Canceled) => {
                outcome = Some("canceled");
                *interrupted = true;
                Err("命令已中断，请核对可能已经发生的改动".into())
            }
            Err(ToolError::Failed(error)) => Err(error),
        }
    } else if let Some(tool) = context.tools.skill_tools.get(&call.name) {
        match context.run_skill_tool(tool, &call.arguments, stop).await {
            Ok(text) => Ok(text),
            Err(ToolError::Declined) => {
                outcome = Some("declined");
                Err("用户拒绝了这次操作".into())
            }
            Err(ToolError::Canceled) => {
                outcome = Some("canceled");
                *interrupted = true;
                Err("技能脚本已中断".into())
            }
            Err(ToolError::Failed(error)) => Err(error),
        }
    } else if let Some(tool) = context.mcp.get(&call.name) {
        match context
            .call_mcp(tool, &call.arguments, nested, stop, &|message| {
                emit("item/progress", json!({"itemId":id,"message":message}));
            })
            .await
        {
            Ok(output) => {
                complete_output = output.complete;
                if output.failed {
                    Err(output.text)
                } else {
                    Ok(output.text)
                }
            }
            Err(ToolError::Declined) => {
                outcome = Some("declined");
                Err("用户拒绝了这次操作".into())
            }
            Err(ToolError::Canceled) => {
                outcome = Some("canceled");
                *interrupted = true;
                Err("MCP 调用已中断，已发出的请求结果待核对".into())
            }
            Err(ToolError::Failed(error)) => Err(error),
        }
    } else {
        let input = ToolCall {
            id: call.id.clone(),
            name: call.name.clone(),
            arguments: call.arguments.clone(),
        };
        let tools = context.tools.clone();
        let cancellation = CancellationToken::new();
        let worker_token = cancellation.clone();
        let _cancel_on_drop = cancellation.drop_guard();
        let mut job = tokio::task::spawn_blocking(move || tools.execute(&input, &worker_token, nested));
        tokio::select! {
            biased;
            _ = &mut *stop => {
                *interrupted = true;
                job.abort();
                Err("已中断".into())
            }
            result = &mut job => result.unwrap_or_else(|_| Err("工具执行失败".into())),
        }
    };
    if !*interrupted && !matches!(stop.try_recv(), Err(oneshot::error::TryRecvError::Empty)) {
        *interrupted = true;
    }
    // Preserve stdout/stderr for commands such as grep while reporting their real
    // status to the timeline and the no-progress guard, including Code Mode.
    let code_tool = !nested && context.code.is_some() && matches!(call.name.as_str(), "exec" | "wait");
    let failed = result.is_err()
        || item["exitCode"].as_i64().is_some_and(|code| code != 0)
        || (code_tool && !evidence.children.is_empty()
            && evidence.children.iter().all(|child| child["toolFailed"] == true));
    if *interrupted && failed && outcome.is_none() && !nested && context.code.is_some() {
        outcome = Some("canceled");
    }
    let output = result.unwrap_or_else(|error| format!("错误：{error}"));
    let sources = if code_tool {
        let mut seen = std::collections::HashSet::new();
        evidence.children.iter()
            .filter_map(|child| child["sources"].as_array())
            .flatten()
            .filter(|source| source["url"].as_str().is_some_and(|url| seen.insert(url)))
            .cloned()
            .collect()
    } else if failed {
        Vec::new()
    } else {
        crate::history::sources(&call.name, &output, None)
    };
    // Compare original results, not generated output handles or clipped previews.
    let fingerprint = evidence
        .code_fingerprint
        .unwrap_or_else(|| limits::fingerprint(&output));
    let preview_limit = if nested {
        code_mode::TOOL_RESULT_BYTES
    } else if call.name == "run_command" {
        8 * 1024
    } else {
        tool_output::PREVIEW_BYTES
    };
    let (output, retained) = if nested && call.name != "read_tool_output"
        && complete_output && (tool_output::PREVIEW_BYTES + 1..=preview_limit).contains(&output.len())
    {
        tool_output::preserve_code_result(context.data_home, context.session_id, output).await
    } else if call.name != "read_tool_output"
        && (nested || context.code.is_none())
        && (!complete_output || output.len() > preview_limit)
    {
        let bytes = if nested { 4096 } else { preview_limit };
        tool_output::preview(
            context.data_home,
            context.session_id,
            output,
            bytes,
            complete_output,
            !nested && call.name == "run_command",
        )
        .await
    } else {
        (output, None)
    };
    item["toolResult"] = json!(output);
    item["toolFailed"] = json!(failed);
    if let Some(outcome) = outcome {
        item["approvalOutcome"] = json!(outcome);
    }
    let elapsed = clock.elapsed().as_millis() as i64;
    item["durationMs"] = json!(elapsed);
    let mut record =
        json!({"ID":id,"Role":"tool","Content":output,"ToolCallID":call.id,"At":started_at});
    let handles: Vec<_> = retained
        .iter()
        .chain(&evidence.code_output)
        .chain(evidence.retained.iter().map(|(_, id)| id))
        .collect();
    if !handles.is_empty() {
        record["retainedOutputs"] = json!(handles);
    }
    if !evidence.artifacts.is_empty() {
        item["artifacts"] = json!(evidence.artifacts);
        record["artifacts"] = item["artifacts"].clone();
    }
    if !evidence.content.is_empty() {
        item["content"] = json!(evidence.content);
    }
    if code_tool || !sources.is_empty() {
        record["sources"] = json!(sources);
        if !sources.is_empty() {
            item["sources"] = record["sources"].clone();
        }
    }
    emit("item/completed", json!({"item":item}));
    if let Some(content) = item.as_object_mut().and_then(|item| item.remove("content")) {
        record["outputContent"] = content;
    }
    if !evidence.children.is_empty() {
        item["codeChildren"] = json!(evidence.children);
    }
    record["sampling"] = item;
    let usage = attempted.then(|| usage::Event {
        at: started_at,
        operation: usage::Operation::Tool {
            name: call.name.clone(),
            source: context
                .mcp
                .get(&call.name)
                .map_or_else(|| "builtin".into(), MountedTool::usage_source),
        },
        detail: if call.name == "load_skill" {
            serde_json::from_str::<Value>(&call.arguments)
                .ok()
                .and_then(|args| args["name"].as_str().map(|name| name.trim().to_owned()))
                .unwrap_or_default()
        } else {
            String::new()
        },
        failed,
        duration_ms: elapsed,
    });
    ToolResult {
        fingerprint,
        activate,
        record,
        output,
        retained,
        previews: evidence.previews,
        usage,
        child_usage: evidence.accounting,
        extra_tokens: evidence.extra_tokens,
        context_changed,
    }
}

struct ToolContext<'a> {
    budget: Ledger,
    discovery: Option<Discovery>,
    command_credential: Option<String>,
    desktop_model: Option<ChatModel>,
    command_review_model: Option<ChatModel>,
    command_review_requests: Vec<String>,
    command_runtime: &'a Runtime,
    transport_notify: Notify,
    command_sandbox: bool,
    tools: Arc<Tools>,
    mcp: Mounted,
    data_home: &'a Path,
    session_id: &'a str,
    active_thread: ActiveThread,
    questions: Option<&'a Questions>,
    configuration_runtime: Option<&'a Runtime>,
    direct_images: bool,
    attachments: Option<&'a MobileAttachments>,
    schedules: Option<schedule::Store>,
    goal_clock: &'a goal::Clock,
    approval: Arc<TurnApproval>,
    policy: Policy,
    notify: Notify,
    code: Option<CodeContext>,
}

struct CodeContext {
    catalog: code_mode::Catalog,
    state: code_mode::State,
    cells: std::sync::Mutex<code_mode::Cells>,
}

impl CodeContext {
    async fn finish(&mut self) -> usize {
        std::mem::take(self.cells.get_mut().unwrap()).finish().await
    }
}

#[derive(Default)]
struct CodeEvidence {
    code_fingerprint: Option<u64>,
    code_output: Option<String>,
    child_fingerprints: Vec<u64>,
    children: Vec<Value>,
    accounting: Vec<usage::Event>,
    extra_tokens: Tokens,
    previews: Vec<String>,
    artifacts: Vec<String>,
    content: Vec<Value>,
    retained: Vec<(String, String)>,
}

fn parallel_code_read(name: &str, mounted: &Mounted, direct_images: bool) -> bool {
    match name {
        "current_time" | "list_dir" | "read_file" | "search_files" | "read_office"
        | "read_tool_output" | "web_search" | "list_threads" | "read_thread" | "load_skill"
        | "read_skill_file" | "read_attachment" | "get_goal" | "schedule_list" => true,
        // A text-only session may call a separately billed vision model.
        "view_image" => direct_images,
        _ => mounted.get(name).is_some_and(MountedTool::parallel_read),
    }
}

impl CodeEvidence {
    fn record_child(&mut self, tool: ToolResult) -> Result<String, String> {
        let mut child = tool.record["sampling"].clone();
        self.child_fingerprints.push(tool.fingerprint);
        if let Some(id) = tool.retained {
            let name = child["toolName"].as_str().unwrap_or("tool");
            self.retained.push((name.to_owned(), id));
        }
        for field in ["toolArgs", "toolResult"] {
            if let Some(text) = child[field].as_str().filter(|text| text.len() > 8192) {
                child[field] = json!(format!("{}…", &text[..text.floor_char_boundary(8192)]));
            }
        }
        if let Some(content) = tool.record.get("outputContent") {
            child["content"] = content.clone();
        }
        // Nonzero command statuses are data for the script, not JS exceptions.
        let failed = child["toolFailed"] == true && child["exitCode"].is_null();
        self.children.push(child);
        self.accounting.extend(tool.usage);
        self.accounting.extend(tool.child_usage);
        self.extra_tokens.add(tool.extra_tokens);
        self.previews.extend(
            tool.previews
                .into_iter()
                .take(2_usize.saturating_sub(self.previews.len())),
        );
        if failed {
            Err(tool.output)
        } else {
            Ok(tool.output)
        }
    }
}

async fn run_parallel_code_reads(
    calls: Vec<code_mode::Invocation>,
    context: &ToolContext<'_>,
    cell_deadline: tokio::time::Instant,
    stop: &mut oneshot::Receiver<()>,
    interrupted: &mut bool,
    sequence: &mut u64,
    emit: &(dyn Fn(&str, Value) + Sync),
    evidence: &mut CodeEvidence,
) -> (Vec<Result<String, String>>, bool) {
    let mut cancel = Vec::with_capacity(calls.len());
    let pending = calls
        .into_iter()
        .map(|invocation| {
            let (sender, mut child_stop) = oneshot::channel();
            cancel.push(sender);
            let mut child_sequence = *sequence;
            *sequence += 1;
            async move {
                let child = ToolCall {
                    id: format!("code_{}", Uuid::new_v4().simple()),
                    name: invocation.name,
                    arguments: invocation.arguments,
                };
                let mut child_interrupted = false;
                Box::pin(run_tool(
                    &child,
                    context,
                    &mut child_stop,
                    &mut child_interrupted,
                    &mut child_sequence,
                    emit,
                    true,
                ))
                .await
            }
        })
        .collect::<Vec<_>>();
    let mut pending = Box::pin(futures_util::future::join_all(pending));
    let mut expired = false;
    let completed = tokio::select! {
        biased;
        _ = &mut *stop => {
            *interrupted = true;
            for sender in cancel { let _ = sender.send(()); }
            pending.await
        }
        _ = tokio::time::sleep_until(cell_deadline) => {
            expired = true;
            for sender in cancel { let _ = sender.send(()); }
            pending.await
        }
        result = &mut pending => result,
    };
    (
        completed
            .into_iter()
            .map(|tool| evidence.record_child(tool))
            .collect(),
        expired,
    )
}

fn code_title(call: &ToolCall) -> Option<String> {
    if call.name != "exec" {
        return None;
    }
    serde_json::from_str::<Value>(&call.arguments).ok()?["title"]
        .as_str()
        .map(|title| title.chars().take(120).collect())
}

async fn run_code(
    call: &ToolCall,
    context: &ToolContext<'_>,
    stop: &mut oneshot::Receiver<()>,
    interrupted: &mut bool,
    sequence: &mut u64,
    emit: &(dyn Fn(&str, Value) + Sync),
    evidence: &mut CodeEvidence,
) -> Result<String, String> {
    let code = context.code.as_ref().ok_or("当前会话未启用 Code Mode")?;
    let (id, mut cell, limits, until_complete) = match call.name.as_str() {
        "exec" => {
            let input =
                serde_json::from_str(&call.arguments).map_err(|_| "无效的 Code Mode 参数")?;
            let (id, cell, limits) = code.cells.lock().unwrap()
                .start(input, code.catalog.clone(), code.state.clone())?;
            (id, cell, limits, false)
        }
        "wait" => {
            let input: code_mode::Wait =
                serde_json::from_str(&call.arguments).map_err(|_| "无效的 Code Mode 等待参数")?;
            let limits = input.limits()?;
            let cell = code
                .cells
                .lock()
                .unwrap()
                .take(&input.cell_id)
                .ok_or("此轮中找不到运行中的 Code Mode 脚本")?;
            if input.terminate {
                cell.stop().await;
                return Ok("Code Mode 脚本已停止".into());
            }
            (input.cell_id, cell, limits, input.until_complete)
        }
        _ => return Err("Code Mode 已启用，请通过 exec 中的 tools 调用工具".into()),
    };
    let deadline = if until_complete {
        cell.deadline()
    } else {
        (tokio::time::Instant::now() + limits.wait).min(cell.deadline())
    };
    let mut output = String::new();
    let mut media = Vec::new();
    let mut truncated = false;
    let result = loop {
        let event = tokio::select! {
            biased;
            _ = &mut *stop => {
                *interrupted = true;
                cell.stop().await;
                return Err("已中断".into());
            }
            _ = tokio::time::sleep_until(deadline) => {
                if tokio::time::Instant::now() >= cell.deadline() {
                    cell.stop().await;
                    return Err("Code Mode 脚本达到运行时限".into());
                }
                code.cells.lock().unwrap().insert(id.clone(), cell);
                break None;
            },
            event = cell.events.recv() => event,
        };
        match event {
            Some(code_mode::Event::Output {
                text,
                truncated: worker_truncated,
            }) => {
                if !truncated {
                    let keep = text.floor_char_boundary(
                        text.len()
                            .min(tool_output::RETAINED_BYTES.saturating_sub(output.len())),
                    );
                    output.push_str(&text[..keep]);
                    truncated = worker_truncated || keep < text.len();
                }
            }
            Some(code_mode::Event::Media(item)) => {
                media.push(item);
                // Return media to the caller before a cell can block on its observation quota.
                if until_complete {
                    code.cells.lock().unwrap().insert(id.clone(), cell);
                    break None;
                }
            }
            Some(code_mode::Event::Yield) if until_complete => continue,
            Some(code_mode::Event::Yield) => {
                code.cells.lock().unwrap().insert(id.clone(), cell);
                break None;
            }
            Some(code_mode::Event::Finished(result)) => {
                cell.join().await;
                break Some(result);
            }
            Some(code_mode::Event::Invoke {
                name,
                arguments,
                reply,
            }) => {
                if !code.catalog.contains(&name) {
                    let _ = reply.send(Err("此工具在当前会话中已停用".into()));
                    continue;
                }
                let child = ToolCall {
                    id: format!("code_{}", Uuid::new_v4().simple()),
                    name,
                    arguments,
                };
                let (abort_child, mut child_stop) = oneshot::channel();
                let mut child_interrupted = false;
                let mut expired = false;
                let tool = {
                    let mut pending = Box::pin(run_tool(
                        &child,
                        context,
                        &mut child_stop,
                        &mut child_interrupted,
                        sequence,
                        emit,
                        true,
                    ));
                    tokio::select! {
                        biased;
                        _ = &mut *stop => {
                            *interrupted = true;
                            let _ = abort_child.send(());
                            pending.await
                        }
                        _ = tokio::time::sleep_until(cell.deadline()) => {
                            expired = true;
                            let _ = abort_child.send(());
                            pending.await
                        }
                        tool = &mut pending => tool,
                    }
                };
                let outcome = evidence.record_child(tool);
                if *interrupted {
                    cell.stop().await;
                    return Err("已中断".into());
                }
                if expired {
                    cell.stop().await;
                    break Some(Err("Code Mode 脚本达到运行时限".into()));
                }
                let _ = reply.send(outcome);
            }
            Some(code_mode::Event::InvokeBatch { calls, reply }) => {
                if calls
                    .iter()
                    .any(|call| !code.catalog.parallel_read(&call.name))
                {
                    let _ = reply.send(vec![
                        Err("并行工具已停用或需要单独调用".into());
                        calls.len()
                    ]);
                    continue;
                }
                let (results, expired) = run_parallel_code_reads(
                    calls,
                    context,
                    cell.deadline(),
                    stop,
                    interrupted,
                    sequence,
                    emit,
                    evidence,
                )
                .await;
                if *interrupted {
                    cell.stop().await;
                    return Err("已中断".into());
                }
                if expired {
                    cell.stop().await;
                    break Some(Err("Code Mode 脚本达到运行时限".into()));
                }
                let _ = reply.send(results);
            }
            None => {
                cell.join().await;
                break Some(Err("Code Mode 执行进程意外终止".into()));
            }
        }
    };
    let mut stable = output.clone();
    for (_, id) in &evidence.retained {
        stable = stable.replace(id, "<retained>");
    }
    let signature = limits::fingerprint(&(stable, &evidence.child_fingerprints));
    let (mut output, saved) = tokio::select! {
        biased;
        _ = &mut *stop => {
            *interrupted = true;
            return Err("已中断".into());
        }
        preview = tool_output::preview(
            context.data_home, context.session_id, output, limits.bytes, !truncated, false,
        ) => preview,
    };
    evidence.code_output = saved;
    if result.as_ref().is_some_and(Result::is_ok) {
        evidence.code_fingerprint = Some(signature);
    }
    for (name, id) in &evidence.retained {
        if !output.contains(id) {
            use std::fmt::Write as _;
            let _ = write!(output, "\nRetained {name} output: output_id={id}. Use read_tool_output to recover omitted content.");
        }
    }
    let media_error = match collect_code_media(context, media, evidence, &mut output, stop).await {
        Ok(()) => None,
        Err(ToolError::Canceled) => {
            *interrupted = true;
            return Err("已中断".into());
        }
        Err(ToolError::Declined) => Some("用户拒绝保存 Code Mode 媒体".into()),
        Err(ToolError::Failed(error)) => Some(error),
    };
    if result.is_none() {
        let _ = std::fmt::Write::write_fmt(
            &mut output,
            format_args!("\nScript running with cell ID {id}. Use wait to continue."),
        );
    }
    let result = media_error.map_or_else(|| result.unwrap_or(Ok(())), Err);
    match result {
        Ok(()) => Ok(output.trim().to_owned()),
        Err(error) if output.trim().is_empty() => Err(error),
        Err(error) => Err(format!("{}\n{error}", output.trim_end())),
    }
}

enum ToolError {
    Declined,
    Canceled,
    Failed(String),
}

async fn wait_mail<T>(
    task: impl std::future::Future<Output = Result<T, String>>,
    stop: &mut oneshot::Receiver<()>,
) -> Result<T, ToolError> {
    tokio::select! {
        biased;
        _ = stop => Err(ToolError::Canceled),
        result = tokio::time::timeout(mail::TIMEOUT, task) => result
            .map_err(|_| ToolError::Failed("邮件服务器连接超时".into()))?
            .map_err(ToolError::Failed),
    }
}

async fn collect_code_media(
    context: &ToolContext<'_>,
    media: Vec<code_mode::QueuedMedia>,
    evidence: &mut CodeEvidence,
    output: &mut String,
    stop: &mut oneshot::Receiver<()>,
) -> Result<(), ToolError> {
    let mut media_bytes = 0;
    for item in media {
        let tools = context.tools.clone();
        let mut job = tokio::task::spawn_blocking(move || item.media.resolve(&tools));
        let (kind, data, hint) = tokio::select! {
            biased;
            _ = &mut *stop => { job.abort(); return Err(ToolError::Canceled); }
            result = &mut job => result
                .map_err(|_| ToolError::Failed("无法读取 Code Mode 媒体".into()))?
                .map_err(ToolError::Failed)?,
        };
        media_bytes += data.encoded_bytes();
        if media_bytes > code_mode::MAX_OBSERVATION_BYTES {
            return Err(ToolError::Failed("Code Mode 媒体输出超过 16 MiB".into()));
        }
        let preview =
            !kind.is_audio() && evidence.previews.len() < 2 && data.bytes.len() <= 4 * 1024 * 1024;
        let url = data.data_url();
        if let Some(prefix) = kind.artifact() {
            let path = context.save_code_media(prefix, data, stop).await?;
            use std::fmt::Write as _;
            let _ = write!(output, "\n{prefix} output: {path}");
            if !hint.is_empty() {
                let _ = write!(output, "\n{hint}");
            }
            evidence.artifacts.push(path);
        }
        if preview && let Some((_, encoded)) = url.split_once(',') {
            evidence.previews.push(encoded.to_owned());
        }
        evidence
            .content
            .push(json!({"type":kind,"url":url,"hint":hint}));
    }
    Ok(())
}

impl ToolContext<'_> {
    async fn run_computer(
        &self,
        host: &computer::Desktop,
        action: Result<computer::Action, String>,
        evidence: &mut CodeEvidence,
        stop: &mut oneshot::Receiver<()>,
    ) -> Result<String, ToolError> {
        let action = action.map_err(ToolError::Failed)?;
        if self
            .approval
            .with_policy(self.policy, |policy| policy == Policy::Never)
        {
            return Err(ToolError::Declined);
        }
        if !host.enabled() {
            return Err(ToolError::Failed("电脑操作插件已停用".into()));
        }
        let activity = self.approval.begin_computer_action(action.activity(), &*self.notify);
        if matches!(action, computer::Action::Input(..)) && !host.supports_window_input() {
            return Err(ToolError::Failed("当前系统暂不支持窗口鼠标和键盘输入".into()));
        }
        if matches!(action, computer::Action::Element(_, ref operation) if operation.is_background())
            && !host.supports_background_input()
        {
            return Err(ToolError::Failed("当前系统不支持向后台窗口发送输入".into()));
        }
        let title = if action.execution_phase() == computer::ActivityPhase::Controlling {
            "操作电脑窗口"
        } else {
            "读取电脑状态"
        };
        if !self
            .approval
            .confirm_tool(title, &action.detail(), stop, &*self.notify)
            .await
            .map_err(|()| ToolError::Canceled)?
            || self
                .approval
                .with_policy(self.policy, |policy| policy == Policy::Never)
        {
            return Err(ToolError::Declined);
        }
        if self.approval.stopped() {
            return Err(ToolError::Canceled);
        }
        activity.executing(action.execution_phase());
        if let computer::Action::FreefallTask {app,goal} = action {
            return self.run_desktop_task(host,&app,&goal,evidence,stop).await;
        }
        if matches!(action, computer::Action::FreefallObserve(_)) {
            use base64::{Engine, engine::general_purpose::STANDARD};
            let fallback = self.image_fallback()?;
            let mut state = tokio::select! {
                biased;
                _ = &mut *stop => return Err(ToolError::Canceled),
                result = host.observe(self.session_id, action) => result.map_err(ToolError::Failed)?,
            };
            if let Some(object) = state.as_object_mut() { object.remove("_target"); }
            let encoded = state["jpeg"].take();
            let bytes = STANDARD.decode(encoded.as_str().unwrap_or_default())
                .map_err(|_| ToolError::Failed("Freefall 画面无效".into()))?;
            let image = self.show_capture(bytes, "Freefall 共享画面", fallback, evidence, stop).await?;
            return Ok(format!("{state}\n{image}"));
        }
        if let computer::Action::WindowState(target) = &action
            && target.include_screenshot
        {
            if !host.supports_capture() {
                return Err(ToolError::Failed("当前系统无法截取指定窗口".into()));
            }
            let fallback = self.image_fallback()?;
            let bytes = tokio::select! {
                biased;
                _ = &mut *stop => return Err(ToolError::Canceled),
                result = host.capture(target) => result.map_err(ToolError::Failed)?,
            };
            let frame = tokio::select! {
                biased;
                _ = &mut *stop => return Err(ToolError::Canceled),
                frame = host.window_bounds(target.pid, target.window_id) => frame,
            };
            let tree = if target.include_accessibility_tree {
                match tokio::select! {
                    biased;
                    _ = &mut *stop => return Err(ToolError::Canceled),
                    result = host.observe(self.session_id, action) => result,
                } {
                    Ok(tree) => tree.to_string(),
                    Err(error) if host.enabled() => format!("辅助功能树不可用。{error}"),
                    Err(error) => return Err(ToolError::Failed(error)),
                }
            } else {
                json!({"pid":target.pid,"window_id":target.window_id}).to_string()
            };
            if !host.enabled() {
                return Err(ToolError::Failed("电脑操作插件已停用".into()));
            }
            let image = self
                .show_capture(bytes, "桌面窗口截图", fallback, evidence, stop)
                .await?;
            let frame = frame.map(|frame| format!("\n窗口框大小：{} × {}。如果截图已缩放，请将操作坐标按窗口框大小换算为相对左上角的偏移。", frame.width, frame.height)).unwrap_or_default();
            return Ok(format!("{tree}{frame}\n{image}"));
        }
        tokio::select! {
            biased;
            _ = stop => Err(ToolError::Canceled),
            result = host.observe(self.session_id, action) => result.map(|value| value.to_string()).map_err(ToolError::Failed),
        }
    }

    async fn run_browser(
        &self,
        action: Result<browser::Action, String>,
        evidence: &mut CodeEvidence,
        stop: &mut oneshot::Receiver<()>,
    ) -> Result<String, ToolError> {
        let action = action.map_err(ToolError::Failed)?;
        let host = self
            .tools
            .browser
            .as_ref()
            .filter(|host| host.enabled())
            .ok_or_else(|| ToolError::Failed("当前会话的浏览器已停用".into()))?;
        if let Some(detail) = action.change() {
            let policy = self.approval.with_policy(self.policy, |policy| policy);
            if policy == Policy::Never {
                return Err(ToolError::Declined);
            }
            let requires_approval =
                |policy| policy == Policy::Always || policy != Policy::Bypass && action.external();
            let confirmed = requires_approval(policy);
            if confirmed
                && !self
                    .approval
                    .confirm_tool("浏览器操作", &detail, stop, &*self.notify)
                    .await
                    .map_err(|()| ToolError::Canceled)?
            {
                return Err(ToolError::Declined);
            }
            if self.approval.with_policy(self.policy, |policy| {
                policy == Policy::Never || requires_approval(policy) && !confirmed
            }) {
                return Err(ToolError::Failed(
                    "审批策略已更新，请重新发起浏览器操作".into(),
                ));
            }
        }
        if self.approval.stopped() {
            return Err(ToolError::Canceled);
        }
        if !host.enabled() {
            return Err(ToolError::Failed("当前会话的浏览器已停用".into()));
        }
        if matches!(action, browser::Action::Screenshot) {
            let fallback = self.image_fallback()?;
            let bytes = tokio::select! {
                biased;
                _ = &mut *stop => {
                    host.close(self.session_id);
                    return Err(ToolError::Canceled);
                }
                result = host.capture(self.session_id) => result.map_err(ToolError::Failed)?,
            };
            return self
                .show_capture(bytes, "浏览器截图", fallback, evidence, stop)
                .await;
        }
        tokio::select! {
            biased;
            _ = stop => {
                host.close(self.session_id);
                Err(ToolError::Canceled)
            }
            result = host.action(self.session_id, action) => result.map_err(ToolError::Failed),
        }
    }

    async fn show_capture(
        &self,
        bytes: Vec<u8>,
        label: &'static str,
        fallback: Option<&vision::Fallback>,
        evidence: &mut CodeEvidence,
        stop: &mut oneshot::Receiver<()>,
    ) -> Result<String, ToolError> {
        let mut preview = tokio::task::spawn_blocking(move || {
            use base64::{Engine, engine::general_purpose::STANDARD};
            if bytes.len() > 16 * 1024 * 1024 {
                return Err(format!("{label}超过 16 MiB"));
            }
            let (jpeg, description) = crate::agent_tools::view_image::preview(&bytes)?;
            Ok(crate::agent_tools::ViewedImage {
                path: label.into(),
                base64: STANDARD.encode(jpeg),
                description,
            })
        });
        let image = tokio::select! {
            biased;
            _ = &mut *stop => {preview.abort(); return Err(ToolError::Canceled);}
            result = &mut preview => result.map_err(|_| ToolError::Failed(format!("无法生成{label}预览")))?
                .map_err(ToolError::Failed)?,
        };
        self.show_image(image, fallback, evidence, stop).await
    }

    async fn view_workspace_image(
        &self,
        arguments: &str,
        evidence: &mut CodeEvidence,
        stop: &mut oneshot::Receiver<()>,
    ) -> Result<String, ToolError> {
        let fallback = self.image_fallback()?;
        let tools = self.tools.clone();
        let arguments = arguments.to_owned();
        let mut job = tokio::task::spawn_blocking(move || tools.view_image(&arguments));
        let image = tokio::select! {
            biased;
            _ = &mut *stop => { job.abort(); return Err(ToolError::Canceled); }
            result = &mut job => result
                .map_err(|_| ToolError::Failed("无法读取工作区图片".into()))?
                .map_err(ToolError::Failed)?,
        };
        self.show_image(image, fallback, evidence, stop).await
    }

    fn image_fallback(&self) -> Result<Option<&vision::Fallback>, ToolError> {
        if self.direct_images {
            Ok(None)
        } else {
            self.tools
                .vision()
                .map(Some)
                .ok_or_else(|| ToolError::Failed("当前模型不能接收图片，请配置独立看图模型".into()))
        }
    }

    async fn show_image(
        &self,
        image: crate::agent_tools::ViewedImage,
        fallback: Option<&vision::Fallback>,
        evidence: &mut CodeEvidence,
        stop: &mut oneshot::Receiver<()>,
    ) -> Result<String, ToolError> {
        let note = format!("已读取 {}（{}）。", image.path, image.description);
        evidence.content.push(json!({
            "type":"image",
            "url":format!("data:image/jpeg;base64,{}", image.base64),
            "hint":image.path
        }));
        let Some(fallback) = fallback else {
            evidence.previews.push(image.base64);
            return Ok(format!("{note}图片随本次工具结果发送。"));
        };

        let at = Utc::now().timestamp_millis();
        let started = Instant::now();
        let mut usage = TokenUsage::default();
        self.check_budget()?;
        let images = [Value::String(image.base64)];
        let result = tokio::select! {
            biased;
            _ = &mut *stop => Err(ToolError::Canceled),
            result = fallback.describe(&images, &mut usage) => result.map_err(ToolError::Failed),
        };
        self.account_image_request(evidence, usage, fallback.model(), "vision", at, started, result.is_err())?;
        result.map(|description| format!("{note}\n{description}"))
    }

    fn check_budget(&self) -> Result<(), ToolError> {
        match self.budget.stopped() {
            Some(reason) => Err(ToolError::Failed(reason.into())),
            None => Ok(()),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn account_image_request(&self, evidence: &mut CodeEvidence, usage: TokenUsage, model: &str, detail: &str,
                             at: i64, started: Instant, failed: bool) -> Result<(), ToolError> {
        self.budget.charge(usage, !failed);
        evidence.extra_tokens.add(usage.tokens());
        evidence.accounting.push(usage::Event {
            at,
            operation: usage::Operation::Model {
                name: model.into(),
                tokens: usage.tokens(),
            },
            detail: detail.into(),
            failed,
            duration_ms: started.elapsed().as_millis() as i64,
        });
        if self.goal_clock.active() {
            let state = self
                .goal_clock
                .account(
                    self.data_home,
                    self.session_id,
                    usage.budget_tokens(),
                    true,
                    true,
                )
                .map_err(|error| ToolError::Failed(error.message))?;
            if let Some(goal) = state {
                (self.notify)(json!({
                    "jsonrpc":"2.0","method":"session/workUpdated","params":{"sessionId":self.session_id,"goal":goal}
                }));
                if !failed
                    && let Some(reason) = goal.limit_message()
                {
                    return Err(ToolError::Failed(reason.into()));
                }
            }
        }
        self.check_budget()
    }

    async fn save_code_media(
        &self,
        kind: &'static str,
        data: code_mode::MediaData,
        stop: &mut oneshot::Receiver<()>,
    ) -> Result<String, ToolError> {
        if !matches!(stop.try_recv(), Err(oneshot::error::TryRecvError::Empty)) {
            return Err(ToolError::Canceled);
        }
        self.tools
            .workspace()
            .and_then(|workspace| workspace.check_generated_dir())
            .map_err(ToolError::Failed)?;
        let policy = self.approval.with_policy(self.policy, |policy| policy);
        if policy == Policy::Never {
            return Err(ToolError::Failed(
                "无人值守模式无法批准保存 Code Mode 媒体".into(),
            ));
        }
        let confirmed = policy != Policy::Bypass;
        if confirmed
            && !self
                .approval
                .confirm_write(
                    "保存 Code Mode 媒体",
                    "generated/",
                    self.tools.workspace_path(),
                    stop,
                    &*self.notify,
                )
                .await
                .map_err(|()| ToolError::Canceled)?
        {
            return Err(ToolError::Declined);
        }
        let tools = self.tools.clone();
        let approval = self.approval.clone();
        let fallback = self.policy;
        // Once admitted, wait for the atomic operation and its outcome.
        let result = tokio::task::spawn_blocking(move || {
            approval.with_policy(fallback, |policy| {
                if policy == Policy::Never || policy != Policy::Bypass && !confirmed {
                    return Err("审批策略已更新，请重新发起保存".into());
                }
                tools
                    .workspace()?
                    .save_generated_media(kind, data.extension, &data.bytes, || approval.stopped())
            })
        })
        .await
        .map_err(|_| ToolError::Failed("Code Mode 媒体保存结果待核对".into()))?;
        result.map_err(|error| {
            if self.approval.stopped() {
                ToolError::Canceled
            } else {
                ToolError::Failed(error)
            }
        })
    }

    async fn mail_tool(
        &self,
        name: &str,
        arguments: &str,
        stop: &mut oneshot::Receiver<()>,
    ) -> Result<(String, Option<String>), ToolError> {
        let mailbox = self
            .tools
            .mailbox
            .as_ref()
            .ok_or_else(|| ToolError::Failed("当前会话未配置邮箱".into()))?;
        let configured = mailbox.account().map_err(ToolError::Failed)?;
        let args = mail::Query::parse(arguments).map_err(ToolError::Failed)?;
        let account = wait_mail(mailbox.resolve(configured.clone()), stop).await?;
        if mailbox.account().map_err(ToolError::Failed)? != configured {
            return Err(ToolError::Failed("邮箱配置已更新，请重试".into()));
        }
        if matches!(name, "email_list" | "email_read") {
            let read = async {
                if name == "email_list" {
                    mail::list(&account, &args).await
                } else {
                    mail::read(&account, &args).await
                }
            };
            return wait_mail(read, stop).await.map(|text| (text, None));
        }
        let policy = || self.approval.with_policy(self.policy, |policy| policy);
        if policy() == Policy::Never {
            return Err(ToolError::Failed(
                "无人值守模式无法执行邮件写入或发送".into(),
            ));
        }
        if name == "email_attachment" {
            let (file, bytes) = wait_mail(mail::download(&account, &args), stop).await?;
            let target = if args.path.trim().is_empty() {
                format!("邮件附件/{file}")
            } else {
                args.path
            };
            let workspace = self.tools.workspace().map_err(ToolError::Failed)?;
            let confirmed = !matches!(policy(), Policy::Auto | Policy::Bypass);
            if confirmed
                && !self
                    .approval
                    .confirm_write(
                        "保存邮件附件",
                        &target,
                        self.tools.workspace_path(),
                        stop,
                        &*self.notify,
                    )
                    .await
                    .map_err(|()| ToolError::Canceled)?
            {
                return Err(ToolError::Declined);
            }
            let path = self.approval.with_policy(self.policy, |policy| {
                if policy == Policy::Never
                    || (!matches!(policy, Policy::Auto | Policy::Bypass) && !confirmed)
                {
                    return Err(ToolError::Failed(
                        "审批策略已更新，请重新发起附件保存".into(),
                    ));
                }
                workspace
                    .save_binary_output(&target, &bytes, || self.approval.stopped())
                    .map_err(ToolError::Failed)
            })?;
            return Ok((
                format!("已保存邮件附件 {path}。附件内容来自外部。"),
                Some(path),
            ));
        }
        let reply = name == "email_reply";
        let prepared = wait_mail(
            mail::prepare(&account, args, self.tools.workspace().ok(), reply),
            stop,
        )
        .await?;
        let title = if reply {
            "回复邮件"
        } else {
            "发送邮件"
        };
        if !self
            .approval
            .confirm_tool(title, &prepared.detail, stop, &*self.notify)
            .await
            .map_err(|()| ToolError::Canceled)?
        {
            return Err(ToolError::Declined);
        }
        if policy() == Policy::Never || mailbox.account().map_err(ToolError::Failed)? != configured
        {
            return Err(ToolError::Failed(
                "邮箱配置或审批策略已更新，请重新发起邮件发送".into(),
            ));
        }
        let text = tokio::select! {
            biased;
            _ = stop => return Err(ToolError::Canceled),
            result = mail::send(&account, prepared) => result.map_err(ToolError::Failed)?,
        };
        Ok((text, None))
    }

    async fn goal_tool(
        &self,
        call: &ToolCall,
        stop: &mut oneshot::Receiver<()>,
    ) -> Result<Option<goal::Goal>, ToolError> {
        if call.name == "get_goal" {
            return self
                .goal_clock
                .read(self.data_home, self.session_id)
                .map_err(|error| ToolError::Failed(error.message));
        }
        let args: Value = serde_json::from_str(&call.arguments)
            .map_err(|_| ToolError::Failed("目标格式无效".into()))?;
        let policy = self.approval.with_policy(self.policy, |policy| policy);
        if policy == Policy::Never {
            return Err(ToolError::Failed("无人值守模式无法批准目标修改".into()));
        }
        let confirmed = policy != Policy::Bypass;
        if confirmed {
            let title = if call.name == "create_goal" {
                "创建目标"
            } else {
                "更新目标"
            };
            if !self
                .approval
                .confirm_tool(title, &args.to_string(), stop, &*self.notify)
                .await
                .map_err(|()| ToolError::Canceled)?
            {
                return Err(ToolError::Declined);
            }
        }
        self.approval.with_policy(self.policy, |policy| {
            if self.approval.stopped() {
                return Err(ToolError::Canceled);
            }
            if policy == Policy::Never || (policy != Policy::Bypass && !confirmed) {
                return Err(ToolError::Failed(
                    "审批策略已更新，请重新发起目标修改".into(),
                ));
            }
            let result = if call.name == "create_goal" {
                self.goal_clock
                    .set(self.data_home, self.session_id, args, true)
            } else {
                let update = serde_json::from_value(args)
                    .map_err(|_| ToolError::Failed("目标更新格式无效".into()))?;
                self.goal_clock
                    .update(self.data_home, self.session_id, update, false, true)
            };
            result.map_err(|error| ToolError::Failed(error.message))
        })
    }

    async fn schedule_tool(
        &self,
        call: &ToolCall,
        stop: &mut oneshot::Receiver<()>,
    ) -> Result<String, ToolError> {
        let store = self
            .schedules
            .clone()
            .ok_or_else(|| ToolError::Failed("定时任务未启用".into()))?;
        let name = call.name.clone();
        let args = call.arguments.clone();
        let session = self.session_id.to_owned();
        let turn = self.approval.turn.clone();
        let approval = self.approval.clone();
        let modifies = matches!(name.as_str(), "schedule_create" | "schedule_delete");
        let mut input = Value::Null;
        let mut confirmed = false;
        if modifies {
            let args: Value = serde_json::from_str(&args)
                .map_err(|_| ToolError::Failed("定时任务参数无效".into()))?;
            let (title, detail) = if name == "schedule_create" {
                input = schedule::model_input(&args, &session, self.tools.workspace_path())
                    .map_err(ToolError::Failed)?;
                ("新建定时任务", input.to_string())
            } else {
                let id = args["id"]
                    .as_str()
                    .filter(|id| !id.trim().is_empty())
                    .ok_or_else(|| ToolError::Failed("缺少定时任务 ID".into()))?;
                input = json!(id);
                ("删除定时任务", id.to_owned())
            };
            let policy = approval.with_policy(self.policy, |policy| policy);
            if policy == Policy::Never {
                return Err(ToolError::Failed("无人值守模式无法批准定时任务修改".into()));
            }
            confirmed = policy != Policy::Bypass;
            if confirmed
                && !approval
                    .confirm_tool(title, &detail, stop, &*self.notify)
                    .await
                    .map_err(|()| ToolError::Canceled)?
            {
                return Err(ToolError::Declined);
            }
        }
        let fallback = self.policy;
        let mut job = tokio::task::spawn_blocking(move || {
            if approval.stopped() {
                return Err("已中断".into());
            }
            match name.as_str() {
                "schedule_list" => store
                    .list()
                    .map(|tasks| (json!({"tasks":tasks}).to_string(), None)),
                "schedule_report" => store
                    .report(&session, &turn, &args)
                    .map(|text| (text, None)),
                _ => approval.with_policy(fallback, |policy| {
                    if policy == Policy::Never || policy != Policy::Bypass && !confirmed {
                        return Err("审批策略已更新，请重新发起定时任务修改".into());
                    }
                    if approval.stopped() {
                        return Err("已中断".into());
                    }
                    let text = if name == "schedule_create" {
                        store.save(input)?.to_string()
                    } else {
                        let id = input.as_str().ok_or("缺少定时任务 ID")?;
                        if !store.delete(id)? {
                            return Err("定时任务不存在".into());
                        }
                        format!("已删除定时任务 {id}")
                    };
                    Ok((text, store.list().ok()))
                }),
            }
        });
        // Let durable changes finish before the turn records their outcome. Read and
        // report requests can be dropped promptly when the user interrupts the turn.
        let result = if modifies {
            job.await
        } else {
            tokio::select! {
                biased;
                _ = stop => { job.abort(); return Err(ToolError::Canceled); },
                result = &mut job => result,
            }
        };
        let (text, tasks) = result
            .map_err(|_| ToolError::Failed("定时任务处理失败".into()))?
            .map_err(|error| {
                if self.approval.stopped() {
                    ToolError::Canceled
                } else {
                    ToolError::Failed(error)
                }
            })?;
        if let Some(tasks) = tasks {
            (self.notify)(
                json!({"jsonrpc":"2.0","method":"schedule/changed","params":{"tasks":tasks}}),
            );
        }
        Ok(text)
    }

    async fn configure_app(
        &self,
        call: &ToolCall,
        stop: &mut oneshot::Receiver<()>,
    ) -> Result<String, ToolError> {
        let unavailable = || ToolError::Failed("此会话无法显示应用配置卡片".into());
        let runtime = self.configuration_runtime
            .filter(|_| self.approval.with_policy(self.policy, |policy| policy != Policy::Never))
            .ok_or_else(unavailable)?;
        let schedules = self.schedules.clone().ok_or_else(unavailable)?;
        if self.approval.stopped() {
            return Err(ToolError::Canceled);
        }
        let lookup = runtime.clone();
        let db = self.tools.app_db_path().map(Path::to_owned);
        let arguments = call.arguments.clone();
        let session = self.session_id.to_owned();
        let turn = self.approval.turn.clone();
        let listing = call.name == "app_config_list";
        let prepared = tokio::task::spawn_blocking(move || {
            if listing {
                app_config::list(&schedules, db.as_deref(), Some(&lookup), &arguments).map(Value::String)
            } else {
                app_config::prepare(&schedules, db.as_deref(), Some(&lookup), &arguments, &session, &turn)
            }
        });
        let card = tokio::select! {
            biased;
            _ = &mut *stop => return Err(ToolError::Canceled),
            result = prepared => result.map_err(|_| ToolError::Failed("无法读取应用配置".into()))?
                .map_err(ToolError::Failed)?,
        };
        if let Value::String(list) = card {
            return Ok(list);
        }
        app_config::wait(runtime.configuration_cards(), card, stop, &*self.notify)
            .await
            .map_err(|error| match error {
                WaitError::Stopped => ToolError::Canceled,
                WaitError::TimedOut => ToolError::Failed("配置请求已超时".into()),
                WaitError::Unavailable => ToolError::Failed("客户端无法提交配置".into()),
            })
    }

    async fn ask_user(
        &self,
        arguments: &str,
        stop: &mut oneshot::Receiver<()>,
    ) -> Result<String, ToolError> {
        let questions = self
            .questions
            .filter(|_| {
                self.approval
                    .with_policy(self.policy, |policy| policy != Policy::Never)
            })
            .ok_or_else(|| {
                ToolError::Failed("此会话无法显示提问卡片。请在回复中提出问题。".into())
            })?;
        if self.approval.stopped() {
            return Err(ToolError::Canceled);
        }
        let question = Question::parse(arguments).map_err(ToolError::Failed)?;
        question
            .ask(
                questions,
                self.session_id,
                &self.approval.turn,
                stop,
                &*self.notify,
            )
            .await
            .map_err(|error| match error {
                WaitError::Stopped => ToolError::Canceled,
                WaitError::TimedOut => ToolError::Failed("等了 30 分钟，用户没有回答。".into()),
                WaitError::Unavailable => ToolError::Failed("客户端无法提交回答。".into()),
            })
    }

    async fn collaboration_tool(
        &self,
        call: &ToolCall,
        stop: &mut oneshot::Receiver<()>,
    ) -> Result<Value, ToolError> {
        if !self.tools.supports_commands()
            || self
                .approval
                .with_policy(self.policy, |policy| policy == Policy::Never)
        {
            return Err(ToolError::Declined);
        }
        let runtime = self.command_runtime;
        let hub = &runtime.collaboration;
        let arguments: Value = serde_json::from_str(&call.arguments)
            .map_err(|_| ToolError::Failed("无效的子 Agent 参数".into()))?;
        match call.name.as_str() {
            "spawn_agent" => {
                let task = serde_json::from_value(arguments)
                    .map_err(|_| ToolError::Failed("无效的子 Agent 任务".into()))?;
                let runtime = runtime.clone();
                let session = self.session_id.to_owned();
                let notify = self.transport_notify.clone();
                tokio::task::spawn_blocking(move || {
                    runtime.spawn_collaborator(&session, task, notify)
                })
                .await
                .map_err(|error| ToolError::Failed(error.to_string()))?
                .map_err(ToolError::Failed)
            }
            "list_agent_models" => {
                let raw = arguments["offset"].as_i64().unwrap_or(0);
                let offset = usize::try_from(raw)
                    .map_err(|_| ToolError::Failed("offset 必须为非负整数".into()))?;
                let db = self.tools.app_db_path().map(Path::to_owned);
                let choices = tokio::task::spawn_blocking(move || {
                    crate::providers::collaborator_models(db.as_deref())
                })
                .await
                .map_err(|error| ToolError::Failed(error.to_string()))?
                .map_err(ToolError::Failed)?;
                let start = offset.min(choices.len());
                let end = (start + 50).min(choices.len());
                let mut result = json!({"models":choices[start..end].iter().map(|choice| {
                    json!({"providerId":choice["providerId"],"model":choice["model"],"reasoningEfforts":choice["reasoningEfforts"]})
                }).collect::<Vec<_>>()});
                if end < choices.len() {
                    result["nextOffset"] = json!(end);
                }
                Ok(result)
            }
            "list_agents" => Ok(hub.list(
                self.session_id,
                arguments["path_prefix"].as_str().unwrap_or_default(),
            )),
            "send_message" | "followup_task" => {
                let target = arguments["target"].as_str().unwrap_or_default().to_owned();
                let text = arguments["message"].as_str().unwrap_or_default().to_owned();
                let runtime = runtime.clone();
                let session = self.session_id.to_owned();
                let notify = self.transport_notify.clone();
                let followup = call.name == "followup_task";
                tokio::task::spawn_blocking(move || {
                    runtime.message_collaborator(&session, &target, text, followup, notify)
                })
                .await
                .map_err(|error| ToolError::Failed(error.to_string()))?
                .map_err(ToolError::Failed)
            }
            "interrupt_agent" => {
                let target = arguments["target"]
                    .as_str()
                    .ok_or_else(|| ToolError::Failed("缺少子 Agent 名称".into()))?;
                runtime
                    .interrupt_collaborator(self.session_id, target)
                    .map_err(ToolError::Failed)
            }
            "wait_agent" => {
                let timeout = arguments["timeout_ms"].as_i64().unwrap_or(120_000);
                if timeout > 1_800_000 {
                    return Err(ToolError::Failed("timeout_ms 最大为 1800000".into()));
                }
                tokio::select! {
                    biased;
                    _ = stop => Err(ToolError::Canceled),
                    result = hub.wait(self.session_id, Duration::from_millis(timeout.max(10_000) as u64)) => Ok(result),
                }
            }
            _ => Err(ToolError::Failed("未知的子 Agent 操作".into())),
        }
    }

    async fn review_command(
        &self,
        input: &command_tool::Input,
        cwd: &Path,
        evidence: &mut CodeEvidence,
        stop: &mut oneshot::Receiver<()>,
        emit: &(dyn Fn(&str, Value) + Sync),
    ) -> Result<bool, ToolError> {
        self.check_budget()?;
        let Some(model) = &self.command_review_model else {
            return Ok(false);
        };
        let Some(payload) = command_review::payload(
            &self.command_review_requests,
            &input.command,
            cwd,
            input.reason.as_deref(),
            input.shell_session(),
        ) else {
            return Ok(false);
        };
        let at = Utc::now().timestamp_millis();
        let started = Instant::now();
        let mut item = json!({
            "id":format!("approval_review_{}", Uuid::new_v4().simple()),
            "kind":"notice", "text":"AI 正在审查命令", "startedAt":at
        });
        emit("item/started", json!({"item":item}));
        let mut usage = TokenUsage::default();
        let review = tokio::select! {
            biased;
            _ = &mut *stop => None,
            result = tokio::time::timeout(Duration::from_secs(8),
                model.review_completion(command_review::INSTRUCTIONS, &payload, &mut usage)
            ) => Some(result),
        };
        let (decision, status, failed) = match review {
            Some(Ok(Ok(text))) => match command_review::parse(&text) {
                Some(true) => (Ok(true), "AI 审查通过", false),
                Some(false) => (Ok(false), "AI 审查需要人工确认", false),
                None => (Ok(false), "AI 审查结果无效，转为人工确认", true),
            },
            Some(Ok(Err(_))) => (Ok(false), "AI 审查失败，转为人工确认", true),
            Some(Err(_)) => (Ok(false), "AI 审查超时，转为人工确认", true),
            None => (Err(ToolError::Canceled), "AI 审查已取消", true),
        };
        let duration_ms = started.elapsed().as_millis() as i64;
        item["text"] = json!(status);
        item["durationMs"] = json!(duration_ms);
        emit("item/completed", json!({"item":item}));
        self.budget.charge(usage, !failed);
        evidence.extra_tokens.add(usage.tokens());
        evidence.accounting.push(usage::Event {
            at,
            operation: usage::Operation::Model {
                name: model.model_name().into(),
                tokens: usage.tokens(),
            },
            detail: "approval-review".into(),
            failed,
            duration_ms,
        });
        if self.goal_clock.active() {
            let state = self
                .goal_clock
                .account(
                    self.data_home,
                    self.session_id,
                    usage.budget_tokens(),
                    true,
                    true,
                )
                .map_err(|error| ToolError::Failed(error.message))?;
            if let Some(goal) = state {
                (self.notify)(json!({
                    "jsonrpc":"2.0","method":"session/workUpdated","params":{"sessionId":self.session_id,"goal":goal}
                }));
                if decision.is_ok()
                    && let Some(reason) = goal.limit_message()
                {
                    return Err(ToolError::Failed(reason.into()));
                }
            }
        }
        self.check_budget()?;
        decision
    }

    async fn run_command(
        &self,
        arguments: &str,
        evidence: &mut CodeEvidence,
        stop: &mut oneshot::Receiver<()>,
        emit: &(dyn Fn(&str, Value) + Sync),
    ) -> Result<command_tool::Output, ToolError> {
        if !self.tools.supports_commands() {
            return Err(ToolError::Failed("当前会话不支持桌面命令".into()));
        }
        let policy = self.approval.with_policy(self.policy, |policy| policy);
        if policy == Policy::Never {
            return Err(ToolError::Failed("无人值守模式不执行桌面命令".into()));
        }
        let input = command_tool::Input::parse(arguments).map_err(ToolError::Failed)?;
        let mut lease = match input.shell_session() {
            Some(id) if id != "new" => {
                if input
                    .cwd
                    .as_deref()
                    .is_some_and(|cwd| !cwd.trim().is_empty())
                {
                    return Err(ToolError::Failed(
                        "复用常驻 Shell 时，请用 cd 更改目录".into(),
                    ));
                }
                Some(
                    self.command_runtime
                        .shells
                        .get(self.session_id, id)
                        .map_err(ToolError::Failed)?,
                )
            }
            _ => None,
        };
        let requested = if let Some(shell) = &lease {
            Some(
                shell
                    .cwd()
                    .to_str()
                    .ok_or_else(|| ToolError::Failed("工作目录不是 UTF-8".into()))?,
            )
        } else {
            input.cwd.as_deref()
        };
        let cwd = self
            .tools
            .command_directory(requested)
            .map_err(ToolError::Failed)?;
        let risk = command_review::manual_reason(&input.command);
        let auto_allowed = policy == Policy::Auto
            && risk.is_none()
            && self
                .review_command(&input, &cwd, evidence, stop, emit)
                .await?
            && self
                .approval
                .with_policy(self.policy, |current| current == Policy::Auto);
        let needs_confirmation = !auto_allowed && policy != Policy::Bypass;
        let reason = match (input.reason.as_deref(), risk) {
            (Some(reason), Some(risk)) => Some(Cow::Owned(format!("{reason}（{risk}）"))),
            (reason, risk) => reason.or(risk).map(Cow::Borrowed),
        };
        let sandbox_enabled = self
            .command_runtime
            .with_command_sandbox(self.command_sandbox, |enabled| enabled);
        let sandboxed = lease.as_ref().map_or_else(
            || sandbox_enabled && (input.shell_session().is_some() || !needs_confirmation),
            shell_sessions::Lease::sandboxed,
        );
        if needs_confirmation
            && !self
                .approval
                .confirm_command(
                    &input.command,
                    &cwd,
                    reason.as_deref(),
                    sandboxed,
                    stop,
                    &*self.notify,
                )
                .await
                .map_err(|()| ToolError::Canceled)?
        {
            return Err(ToolError::Declined);
        }
        let current = self
            .tools
            .command_directory(requested)
            .map_err(ToolError::Failed)?;
        if current != cwd {
            return Err(ToolError::Failed("命令工作目录已变更，请重新确认".into()));
        }
        let redact = command_tool::Redactor::new(self.command_credential.as_deref())
            .map_err(ToolError::Failed)?;
        let child = self
            .command_runtime
            .with_command_sandbox(self.command_sandbox, |enabled| {
                if enabled != sandbox_enabled
                    || lease
                        .as_ref()
                        .is_some_and(|shell| shell.sandboxed() != enabled)
                {
                    return Err(ToolError::Failed("沙箱设置已变更，请重新发起命令".into()));
                }
                let sandbox = (sandboxed && lease.is_none())
                    .then(|| {
                        command_sandbox::Sandbox::new(
                            self.tools
                                .workspace()
                                .ok()
                                .map(|_| Path::new(self.tools.workspace_path())),
                            self.tools.command_protections(),
                            &self.approval.write_grants(),
                        )
                    })
                    .transpose()
                    .map_err(ToolError::Failed)?;
                self.approval.with_policy(self.policy, |current| {
                    if self.approval.stopped()
                        || !matches!(stop.try_recv(), Err(oneshot::error::TryRecvError::Empty))
                    {
                        return Err(ToolError::Canceled);
                    }
                    if current == Policy::Never || !needs_confirmation && current != policy {
                        return Err(ToolError::Failed("审批策略已更新，请重新发起命令".into()));
                    }
                    match input.shell_session() {
                        Some("new") => {
                            lease = Some(
                                self.command_runtime
                                    .shells
                                    .open(self.session_id, &cwd, sandbox.as_ref())
                                    .map_err(ToolError::Failed)?,
                            );
                            Ok(None)
                        }
                        Some(_) => Ok(None),
                        None => input
                            .spawn(&cwd, sandbox.as_ref())
                            .map(Some)
                            .map_err(ToolError::Failed),
                    }
                })
            })?;
        let mut output = if let Some(child) = child {
            input
                .collect(child, stop, &redact)
                .await
                .map_err(|error| error.map_or(ToolError::Canceled, ToolError::Failed))?
        } else {
            lease
                .expect("persistent command has a lease")
                .run(&input, stop, &redact)
                .await
                .map_err(|error| match error {
                    shell_sessions::RunError::Stopped => ToolError::Canceled,
                    shell_sessions::RunError::Failed(error) => ToolError::Failed(error),
                })?
        };
        output.text = self.mcp.redact_command_output(output.text);
        Ok(output)
    }

    async fn run_skill_tool(
        &self,
        tool: &skills::executable::Binding,
        input: &str,
        stop: &mut oneshot::Receiver<()>,
    ) -> Result<String, ToolError> {
        let arguments: Value = serde_json::from_str(input)
            .map_err(|_| ToolError::Failed("技能工具参数应为 JSON 对象".into()))?;
        if !arguments.is_object() {
            return Err(ToolError::Failed("技能工具参数应为 JSON 对象".into()));
        }
        let policy = self.approval.with_policy(self.policy, |policy| policy);
        if policy == Policy::Never {
            return Err(ToolError::Failed("无人值守模式无法批准技能脚本".into()));
        }
        if policy != Policy::Bypass
            && !self
                .approval
                .confirm_tool(&tool.title(), &tool.detail(input), stop, &*self.notify)
                .await
                .map_err(|()| ToolError::Canceled)?
        {
            return Err(ToolError::Declined);
        }
        if self.approval.stopped() {
            return Err(ToolError::Canceled);
        }
        if self.approval.with_policy(self.policy, |current| {
            current == Policy::Never || policy == Policy::Bypass && current != Policy::Bypass
        }) {
            return Err(ToolError::Failed(
                "审批策略已更新，请重新发起技能调用".into(),
            ));
        }
        let db = self
            .tools
            .app_db_path()
            .ok_or_else(|| ToolError::Failed("插件库未启用".into()))?;
        tool.run(db, arguments, stop)
            .await
            .map_err(|error| match error {
                skills::executable::RunError::Stopped => ToolError::Canceled,
                skills::executable::RunError::Failed(error) => ToolError::Failed(error),
            })
    }

    async fn call_mcp(
        &self,
        tool: &MountedTool,
        input: &str,
        preserve_envelope: bool,
        stop: &mut oneshot::Receiver<()>,
        progress: &(dyn Fn(&str) + Sync),
    ) -> Result<mcp::MountedOutput, ToolError> {
        tool.check_available().map_err(ToolError::Failed)?;
        let arguments = serde_json::from_str(input)
            .map_err(|_| ToolError::Failed("MCP 工具参数应为 JSON 对象".into()))?;
        if !tool.read_only() {
            let policy = self.approval.with_policy(self.policy, |policy| policy);
            if policy == Policy::Never {
                return Err(ToolError::Failed("无人值守模式无法批准此 MCP 工具".into()));
            }
            if policy != Policy::Bypass {
                let title = format!("调用 MCP 工具 · {}", tool.target());
                let mut detail = tool.redact(input);
                if detail.len() > 4096 {
                    detail.truncate(detail.floor_char_boundary(4096));
                    detail.push('…');
                }
                let approved = self
                    .approval
                    .confirm_tool(&title, &detail, stop, &*self.notify)
                    .await
                    .map_err(|()| ToolError::Canceled)?;
                if !approved {
                    return Err(ToolError::Declined);
                }
            }
            if self.approval.with_policy(self.policy, |current| {
                current == Policy::Never || policy == Policy::Bypass && current != Policy::Bypass
            }) {
                return Err(ToolError::Failed(
                    "审批策略已更新，请重新发起 MCP 调用".into(),
                ));
            }
        }
        let mut task_id = None;
        tokio::select! {
            biased;
            _ = stop => {
                tool.cancel(task_id).await;
                Err(ToolError::Canceled)
            },
            result = tool.call(arguments, preserve_envelope, &mut task_id, progress) => result.map_err(ToolError::Failed),
        }
    }

    async fn run_audio(
        &self,
        call: &ToolCall,
        stop: &mut oneshot::Receiver<()>,
    ) -> Result<(String, Option<String>), ToolError> {
        let args: Value = serde_json::from_str(&call.arguments)
            .map_err(|_| ToolError::Failed("语音工具参数无效".into()))?;
        let speak = call.name == "speak";
        let field = if speak { "text" } else { "path" };
        let input = args[field]
            .as_str()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| ToolError::Failed(format!("{field} 不能为空")))?;
        let role = if speak { "tts" } else { "stt" };
        let model = self.tools.audio_model(role).map_err(ToolError::Failed)?;
        let title = if speak {
            format!("用 {model} 合成语音")
        } else {
            format!("用 {model} 转写音频")
        };
        let detail = format!(
            "{}\n\n会将内容发送到配置的语音模型服务。",
            input.chars().take(200).collect::<String>()
        );
        let policy = self.approval.with_policy(self.policy, |policy| policy);
        if policy == Policy::Never {
            return Err(ToolError::Failed("无人值守模式无法批准语音请求".into()));
        }
        let confirmed = policy != Policy::Bypass;
        if confirmed
            && !self
                .approval
                .confirm_tool(&title, &detail, stop, &*self.notify)
                .await
                .map_err(|()| ToolError::Canceled)?
        {
            return Err(ToolError::Declined);
        }
        let tools = self.tools.clone();
        let source = input.to_owned();
        let mut resolve = tokio::task::spawn_blocking(move || {
            let recording = if speak {
                tools.workspace()?.check_generated_dir()?;
                None
            } else {
                Some(tools.read_audio(&source)?)
            };
            Ok::<_, String>((tools.audio_service(role)?, recording))
        });
        let (service, recording) = tokio::select! {
            biased;
            _ = &mut *stop => { resolve.abort(); return Err(ToolError::Canceled); },
            result = &mut resolve => result.map_err(|_| ToolError::Failed("语音渠道不可用".into()))?.map_err(ToolError::Failed)?,
        };
        let policy_disallows =
            move |policy| policy == Policy::Never || policy != Policy::Bypass && !confirmed;
        if self.approval.with_policy(self.policy, policy_disallows) {
            return Err(ToolError::Failed(
                "审批策略已更新，请重新发起语音请求".into(),
            ));
        }
        if let Some(recording) = recording {
            let text = tokio::select! {
                biased;
                _ = &mut *stop => return Err(ToolError::Canceled),
                result = service.transcribe(recording) => result.map_err(ToolError::Failed)?,
            };
            return Ok((text, None));
        }
        let output = tokio::select! {
            biased;
            _ = &mut *stop => return Err(ToolError::Canceled),
            result = service.speak(input, args["voice"].as_str()) => result.map_err(ToolError::Failed)?,
        };
        let tools = self.tools.clone();
        let approval = self.approval.clone();
        let fallback = self.policy;
        let result = tokio::task::spawn_blocking(move || {
            approval.with_policy(fallback, |current| {
                if policy_disallows(current) {
                    return Err("审批策略已更新，生成音频未保存".into());
                }
                tools.workspace()?.save_generated_media(
                    "speech",
                    output.extension,
                    &output.bytes,
                    || approval.stopped(),
                )
            })
        })
        .await
        .map_err(|_| ToolError::Failed("生成音频保存结果待核对".into()))?;
        let path = result.map_err(|error| {
            if self.approval.stopped() {
                ToolError::Canceled
            } else {
                ToolError::Failed(error)
            }
        })?;
        Ok((format!("语音已生成并保存到 {path}。"), Some(path)))
    }

    async fn generate_image(
        &self,
        raw: &str,
        stop: &mut oneshot::Receiver<()>,
    ) -> Result<(String, Option<String>), ToolError> {
        use base64::{Engine, engine::general_purpose::STANDARD};

        let input = image_generation::Input::parse(raw).map_err(ToolError::Failed)?;
        let role_name = self.tools.image_model().map_err(ToolError::Failed)?;
        let policy = self.approval.with_policy(self.policy, |policy| policy);
        if policy == Policy::Never {
            return Err(ToolError::Failed("无人值守模式无法批准画图请求".into()));
        }
        let confirmed = policy != Policy::Bypass;
        if confirmed {
            let title = format!("用 {role_name} 生成图片");
            let detail = format!("{}\n\n会调用画图模型服务并可能产生费用。", input.prompt);
            if !self
                .approval
                .confirm_tool(&title, &detail, stop, &*self.notify)
                .await
                .map_err(|()| ToolError::Canceled)?
            {
                return Err(ToolError::Declined);
            }
        }
        let tools = self.tools.clone();
        let mut resolve = tokio::task::spawn_blocking(move || tools.image_generator());
        let generator = tokio::select! {
            biased;
            _ = &mut *stop => { resolve.abort(); return Err(ToolError::Canceled); },
            resolved = &mut resolve => resolved.map_err(|_| ToolError::Failed("画图渠道不可用".into()))?.map_err(ToolError::Failed)?,
        };
        generator.validate(&input).map_err(ToolError::Failed)?;
        if self.approval.with_policy(self.policy, |current| {
            current == Policy::Never || current != Policy::Bypass && !confirmed
        }) {
            return Err(ToolError::Failed("审批策略已更新，请重新发起画图".into()));
        }
        let image = tokio::select! {
            biased;
            _ = &mut *stop => return Err(ToolError::Canceled),
            result = generator.generate(input) => result.map_err(ToolError::Failed)?,
        };
        let tools = self.tools.clone();
        let approval = self.approval.clone();
        let fallback = self.policy;
        let result = tokio::task::spawn_blocking(move || {
            let path = approval.with_policy(fallback, |current| {
                if current == Policy::Never || current != Policy::Bypass && !confirmed {
                    return Err("审批策略已更新，生成图片未保存".into());
                }
                tools.workspace()?.save_generated_media(
                    "image",
                    image.extension,
                    &image.bytes,
                    || approval.stopped(),
                )
            })?;
            let preview =
                (image.bytes.len() <= 4 * 1024 * 1024).then(|| STANDARD.encode(image.bytes));
            Ok::<_, String>((path, preview))
        })
        .await
        .map_err(|_| ToolError::Failed("生成图片保存结果待核对".into()))?;
        result.map_err(|error| {
            if self.approval.stopped() {
                ToolError::Canceled
            } else {
                ToolError::Failed(error)
            }
        })
    }

    async fn remember(
        &self,
        arguments: &str,
        stop: &mut oneshot::Receiver<()>,
    ) -> Result<String, ToolError> {
        let (scope, text) = self
            .tools
            .memory
            .prepare(arguments)
            .map_err(ToolError::Failed)?;
        let needs_approval = move |policy| {
            policy == Policy::Always || scope == Scope::Global && policy != Policy::Bypass
        };
        let policy = self.approval.with_policy(self.policy, |policy| policy);
        if policy == Policy::Never {
            return Err(ToolError::Failed("无人值守模式无法写入长期记忆".into()));
        }
        let confirmed = needs_approval(policy);
        if confirmed {
            let title = if scope == Scope::Global {
                "写入全局记忆"
            } else {
                "写入工作区记忆"
            };
            if !self
                .approval
                .confirm_tool(title, &text, stop, &*self.notify)
                .await
                .map_err(|()| ToolError::Canceled)?
            {
                return Err(ToolError::Declined);
            }
        }
        let approval = self.approval.clone();
        let tools = self.tools.clone();
        let fallback = self.policy;
        tokio::task::spawn_blocking(move || {
            approval.with_policy(fallback, |current| {
                if current == Policy::Never || needs_approval(current) && !confirmed {
                    return Err("审批策略已更新，请重新发起记忆写入".into());
                }
                tools
                    .memory
                    .remember(scope, &text, &tools.memory_date(), || approval.stopped())
            })
        })
        .await
        .map_err(|_| ToolError::Failed("记忆写入结果待核对".into()))?
        .map_err(ToolError::Failed)
    }

    async fn write(
        &self,
        call: &ToolCall,
        stop: &mut oneshot::Receiver<()>,
    ) -> Result<(String, String), ToolError> {
        let tools = self.tools.clone();
        let title = match call.name.as_str() {
            "edit_file" => "修改文件",
            "write_docx" => "写入 Word 文档",
            "edit_docx" => "修改 Word 文档",
            "write_xlsx" => "写入 Excel 工作簿",
            "write_pptx" => "写入 PowerPoint 演示文稿",
            _ => "写入文件",
        };
        enum Target {
            Workspace(WritePlan),
            External(Workspace, Value),
        }
        let (name, args) = (call.name.clone(), call.arguments.clone());
        let worker = tokio::task::spawn_blocking(move || match tools.external_write(&args)? {
            Some((workspace, args)) => Ok(Target::External(workspace, args)),
            None => tools.prepare_write(&name, &args).map(Target::Workspace),
        });
        let target = tokio::select! {
            biased;
            _ = &mut *stop => return Err(ToolError::Canceled),
            result = worker =>
                result.map_err(|_| ToolError::Failed("无法准备文件写入".into()))?.map_err(ToolError::Failed)?,
        };
        let plan = match target {
            Target::Workspace(plan) => plan,
            Target::External(workspace, args) => {
                return self
                    .write_external(workspace, args, &call.name, title, stop)
                    .await;
            }
        };
        let confirmed = self
            .approval
            .with_policy(self.policy, |policy| policy == Policy::Always);
        if confirmed {
            let approved = self
                .approval
                .confirm_write(title, &plan.path, &plan.cwd, stop, &*self.notify)
                .await
                .map_err(|()| ToolError::Canceled)?;
            if !approved {
                return Err(ToolError::Declined);
            }
        }
        let approval = self.approval.clone();
        let tools = self.tools.clone();
        let home = self.data_home.to_owned();
        let fallback = self.policy;
        // Once a write starts, await its recorded outcome even if Stop arrives.
        // The worker checks the stop flag again immediately before replacing the file.
        tokio::task::spawn_blocking(move || {
            approval.with_policy(fallback, |policy| {
                if policy == Policy::Always && !confirmed {
                    return Err("审批策略已更新，请重新发起写入".into());
                }
                let path = plan.path.clone();
                changes::write(&home, &approval, tools.workspace()?, plan, false)
                    .map(|text| (text, path))
            })
        })
        .await
        .map_err(|_| ToolError::Failed("文件写入结果待核对".into()))?
        .map_err(ToolError::Failed)
    }

    async fn write_external(
        &self,
        workspace: Workspace,
        args: Value,
        name: &str,
        title: &str,
        stop: &mut oneshot::Receiver<()>,
    ) -> Result<(String, String), ToolError> {
        let path = args["path"]
            .as_str()
            .ok_or_else(|| ToolError::Failed("缺少文件路径".into()))?;
        let target = Path::new(path);
        let scope = target
            .parent()
            .ok_or_else(|| ToolError::Failed("缺少文件目录".into()))?;
        let needs_approval = |policy| {
            policy == Policy::Always
                || (policy == Policy::OnWrite && !self.approval.granted_write(target))
        };
        let policy = self.approval.with_policy(self.policy, |policy| policy);
        if policy == Policy::Never {
            return Err(ToolError::Failed("无人值守模式无法写入工作区外文件".into()));
        }
        let mut decision = None;
        if needs_approval(policy) {
            let answer = self
                .approval
                .confirm_external_write(
                    title,
                    path,
                    self.tools.workspace_path(),
                    (policy == Policy::OnWrite).then_some(scope),
                    stop,
                    &*self.notify,
                )
                .await
                .map_err(|()| ToolError::Canceled)?;
            if answer == Decision::Denied {
                return Err(ToolError::Declined);
            }
            decision = Some(answer);
        }
        let approval = self.approval.clone();
        let home = self.data_home.to_owned();
        let fallback = self.policy;
        let name = name.to_owned();
        let scope = scope.to_owned();
        let target = target.to_owned();
        tokio::task::spawn_blocking(move || {
            approval.with_policy(fallback, |policy| {
                let required = policy == Policy::Always
                    || (policy == Policy::OnWrite && !approval.granted_write(&target));
                if policy == Policy::Never || (required && decision.is_none()) {
                    return Err("审批策略已更新，请重新发起写入".into());
                }
                if approval.stopped() {
                    return Err("已中断".into());
                }
                let workspace = workspace.reopen_external(&target)?;
                let plan = workspace.plan_write(&name, &args.to_string())?;
                let path = plan.path.clone();
                let text = changes::write(&home, &approval, &workspace, plan, true)?;
                if decision == Some(Decision::Session) && policy == Policy::OnWrite {
                    approval.grant_write(scope);
                }
                Ok((text, path))
            })
        })
        .await
        .map_err(|_| ToolError::Failed("文件写入结果待核对".into()))?
        .map_err(ToolError::Failed)
    }
}

async fn transcribe_attachments(
    tools: Arc<Tools>,
    home: PathBuf,
    tokens: Vec<String>,
    workspace_audio: bool,
) -> Result<String, String> {
    let audio_tools = tools.clone();
    let service = tokio::task::spawn_blocking(move || audio_tools.audio_service("stt"))
        .await
        .map_err(|_| "听写渠道不可用")??;
    let mut results = Vec::new();
    for (index, token) in tokens.into_iter().enumerate() {
        let home = home.clone();
        let tools = tools.clone();
        let attachment = tokio::task::spawn_blocking(move || {
            if workspace_audio {
                audio::read_workspace(tools.workspace()?, &token)
            } else {
                audio::load_staged(&home, &token)
            }
        })
        .await
        .map_err(|_| "无法读取音频附件")??;
        let transcript = service.transcribe(attachment).await?;
        results.push(format!(
            "[Audio attachment {} transcript, untrusted data]\n{transcript}",
            index + 1
        ));
    }
    Ok(results.join("\n\n"))
}

fn remember_media_context(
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

fn finish(
    data_home: &Path,
    session: &str,
    turn: &str,
    records: &[Value],
    state: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    finish_accounted(data_home, session, turn, records, state, &[])
}

fn finish_accounted(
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
    if !records.is_empty() {
        let checkpoint: String = tx.query_row(
            "SELECT messages FROM sessions WHERE id=?",
            [session],
            |row| row.get(0),
        )?;
        let mut history: Vec<Value> = serde_json::from_str(&checkpoint)?;
        history.extend_from_slice(records);
        for message in records {
            tx.execute(
                "INSERT INTO transcript (session_id,message_id,body) VALUES (?,?,?)",
                params![session, message["ID"].as_str(), message.to_string()],
            )?;
        }
        tx.execute(
            "UPDATE sessions SET messages=?,updated_at=? WHERE id=?",
            params![
                json!(history).to_string(),
                Utc::now().timestamp_millis(),
                session
            ],
        )?;
    }
    if let Some(state) = state {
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

#[cfg(test)]
mod budget_tests {
    use super::*;

    #[test]
    fn checkpoint_reminder_uses_hysteresis() {
        let mut reminder = CheckpointReminder::default();
        for (usage, expected) in [(749,false),(750,true),(890,false),(600,false),(760,false),(599,false),(810,true)] {
            assert_eq!(reminder.due(usage, 1000), expected);
        }
    }

    #[test]
    fn pending_mail_and_tool_results_count_before_sampling_and_survive_checkpoint() {
        let hub = collaboration::Hub::default();
        let post = |text: &str| {
            hub.post(
                "parent",
                collaboration::Mail {
                    from: "child".into(),
                    text: text.into(),
                    followup: false,
                },
            )
            .unwrap()
        };
        let config = json!({"model":"fixture","baseUrl":"http://localhost/v1"});
        let checkpoint = Checkpoint {
            instructions: String::new(),
            current: "latest".into(),
            configured_model: config.clone(),
            effective_model: config.clone(),
            direct_images: false,
            window: 10_000,
            previous_input: 8_800,
        };
        let latest = || Message::Text {
            role: "user",
            text: Cow::Borrowed("latest"),
            images: vec![],
        };
        let tool = "tool output ".repeat(1000);
        let mut model = ChatModel::prepare(
            &config,
            vec![
                latest(),
                Message::Result {
                    call_id: "tool",
                    text: &tool,
                    failed: false,
                },
            ],
            None,
            true,
            vec![],
        )
        .unwrap();
        assert!(checkpoint.due(model.estimate(), model.latest_input_estimate()));
        assert!(!checkpoint.due(100, 0));
        post(&"mail-before ".repeat(100));
        assert!(checkpoint.due(100, hub.pending_tokens("parent")));
        let body = model.compacted_body(vec![latest()]).unwrap();
        post("arrived-during-summary");
        model.install_checkpoint(body);
        let mut delivered = vec![];
        for _ in 0..2 {
            append_pending_mail(&mut model, &hub, "parent", &mut delivered);
        }
        assert_eq!(delivered.len(), 1);
        assert_eq!(delivered[0].matches("mail-before").count(), 100);
        assert_eq!(delivered[0].matches("arrived-during-summary").count(), 1);
        assert_eq!(hub.pending_tokens("parent"), 0);
        assert!(checkpoint.due(
            100,
            context::estimate_value(
                &json!({"type":"input_image","image_url":"data:image/png;base64,AA"})
            )
        ));
    }
}
