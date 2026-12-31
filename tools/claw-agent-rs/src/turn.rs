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
    app_config,
    approval::{Decision, Policy, TurnApproval},
    attachments::{Claim, Store, mobile::Mobile as MobileAttachments},
    audio, browser, changes,
    chat_model::{
        ChatModel, Image, Message, ModelError, StreamDelta, TOOL_PREVIEW_TEXT, TokenUsage, Tokens,
        ToolCall, is_legacy_tool_preview, read_images, replay_tool_previews,
    },
    code_mode, collaboration, command_review, command_sandbox, command_tool, computer, context,
    goal,
    history::thread,
    host_request::WaitError,
    image_generation, mail,
    mcp::{self, Mounted, MountedTool},
    memory::{self, Scope},
    question::{Question, Questions},
    runtime::{Runtime, RuntimeCapabilities},
    schedule,
    session_store::{has_column, open_existing_for_write},
    shell_sessions, skills, tool_output, usage, vision,
};

mod prepare;
pub(crate) use prepare::{
    active_session, admit_with_services, claim, prepare_agent_followup, prepare_child,
    submission_db,
};
use prepare::{device_zone, wire_messages};
mod registry;
pub(crate) use registry::context_tools;
use registry::{configuration_available, session_tools, tool_definitions};
mod sampling;
use sampling::*;
mod checkpoint;
mod execution;
use execution::run_tool;
mod code;
use code::{code_title, parallel_code_read, run_code};
mod persistence;
use persistence::*;
mod commands;
mod files;
mod host_tools;
mod media;
use media::transcribe_attachments;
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
    capabilities: RuntimeCapabilities,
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
    pub(crate) capabilities: RuntimeCapabilities,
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

type Notify = Arc<dyn Fn(Value) + Send + Sync>;
pub(crate) type ActiveThread = Arc<dyn Fn(&str) -> bool + Send + Sync>;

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
            capabilities,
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
        let mounted = if let Some(config) =
            mcp.filter(|_| model.tools_enabled() && capabilities.mcp)
        {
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
        let update_mcp = |mounted: &Mounted,
                          model: &mut ChatModel,
                          tools: &Tools,
                          discovery: &mut Option<Discovery>| {
            let definitions = tool_definitions(
                capabilities,
                tools,
                user_input,
                has_schedules,
                desktop_configuration,
                policy,
                direct_images,
                text.unwrap_or_default(),
            )
            .into_iter()
            .chain(mounted.definitions())
            .collect::<Vec<_>>();
            let (definitions, folded, catalog) = if code_enabled {
                let catalog = code_mode::Catalog::new(
                    definitions
                        .into_iter()
                        .filter(|definition| definition["name"] != "context_archive")
                        .collect(),
                    |name| parallel_code_read(name, mounted, direct_images),
                );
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
                    definitions,
                    text.unwrap_or_default(),
                    has_goal,
                    previous_office,
                    !references.is_empty(),
                    discovery.as_ref(),
                );
                model.replace_tools(mounted.advertise(next.visible()));
                *discovery = Some(next);
            } else {
                model.replace_tools(mounted.advertise(definitions));
            }
            catalog
        };
        let mut discovery = None;
        let catalog =
            if !external_text && (mcp.is_some() || code_state.is_some() || native_discovery) {
                update_mcp(&mounted, &mut model, &tools, &mut discovery)
            } else {
                None
            };
        let attachments = attachments.filter(|_| tools.uses_host_attachments());
        let mut tool_context = ToolContext {
            desktop_pending: Default::default(),
            capabilities,
            budget: budget.clone(),
            discovery,
            command_credential: model.credential().map(str::to_owned),
            desktop_model: tools
                .computer
                .as_ref()
                .and_then(|host| host.brain())
                .map(|_| model.command_review_client()),
            command_review_model: tools
                .supports_commands()
                .then(|| model.command_review_client()),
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
            let goal_budget = goal_clock
                .read(&data_home, &session_id)
                .ok()
                .flatten()
                .filter(|goal| goal.status == "active" || goal.status == "budget_exhausted")
                .map(|goal| goal.remaining_budget());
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
                    .map_err(|e| e.to_string())
                    .and(Err(reason.into()));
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
                    let catalog = update_mcp(
                        &tool_context.mcp,
                        &mut model,
                        &tool_context.tools,
                        &mut tool_context.discovery,
                    );
                    if let Some((code, catalog)) = tool_context.code.as_mut().zip(catalog) {
                        code.catalog = catalog;
                    }
                }
            }
            let hub = &configuration_runtime.collaboration;
            let mut estimated = model.estimate();
            // Avoid carrying the expanded schema on short, single-step requests.
            checkpoints_enabled |= round_number >= 3
                || goal_clock.active()
                || estimated.max(checkpoint.previous_input)
                    >= 8192.min(local_window.saturating_mul(3) / 4);
            if !external_text && checkpoints_enabled && model.enable_checkpoints() {
                estimated = model.estimate();
            }
            let load = estimated.max(
                checkpoint
                    .previous_input
                    .saturating_add(estimated.saturating_sub(sampled_estimate)),
            );
            // Best effort. Failure to retain or encode leaves the original request intact.
            if !external_text
                && model.tools_enabled()
                && let Ok(Some(body)) = context::auto::project(
                    &data_home,
                    &session_id,
                    load,
                    checkpoint.window,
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
                            final_result =
                                finish(&data_home, &session_id, &turn_id, &[], Some("completed"))
                                    .map_err(|error| error.to_string())
                                    .and(Err(reason));
                            break;
                        }
                    }
                    Err(error) => {
                        let state = if budget.stopped().is_some() {
                            "completed"
                        } else {
                            "uncertain"
                        };
                        final_result = finish(&data_home, &session_id, &turn_id, &[], Some(state))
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
            let mut status =
                (!external_text).then(|| meter(&model, turn_tokens, checkpoint.window));
            if let Some(status) = &status {
                emit("turn/runtime", status.clone());
            }
            if let Some(status) = &mut status
                && model.tools_enabled()
                && !focused_mcp
                && reminder.due(
                    status["estimatedTokens"]
                        .as_u64()
                        .unwrap_or_default()
                        .max(checkpoint.previous_input),
                    local_window,
                )
            {
                model.enable_checkpoints();
                status["checkpointSuggested"] = json!(true);
            }
            if let Some(status) = &mut status
                && scheduled
                && round_number >= SCHEDULED_TOOL_ROUNDS
            {
                status["toolRoundsLeft"] =
                    json!((SCHEDULED_TOOL_ROUNDS + 1).saturating_sub(round_number));
            }
            let model_status = status.as_ref().filter(|state| {
                let estimate = state["estimatedTokens"].as_u64().unwrap_or_default();
                model.tools_enabled()
                    && (budget.enabled()
                        || state["toolRoundsLeft"].is_number()
                        || state["checkpointSuggested"] == true
                        || goal_was_active
                        || round_number % 5 == 0
                        || (checkpoint.window > 0
                            && estimate >= checkpoint.window.saturating_mul(7) / 10))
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
            if std::mem::take(&mut focused_mcp)
                && let Some(index) = &tool_context.discovery
            {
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
                        return Err(format!(
                            "本次已达到 {} 轮工具调用上限，最后一批请求未执行。",
                            limit - 1
                        ));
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
                    if !skipped
                        && !interrupted
                        && tool_context.mcp.has_pending()
                        && (call.name != "exec" || tool_context.code.is_some())
                    {
                        let fallback = call.name == "tool_search"
                            && serde_json::from_str::<Value>(&call.arguments)
                                .ok()
                                .is_some_and(|input| {
                                    let query = input["query"].as_str().unwrap_or("").trim();
                                    !query.is_empty()
                                        && query.len() <= 512
                                        && !tool_context
                                            .code
                                            .as_ref()
                                            .is_some_and(|c| c.catalog.has_match(query))
                                        && !tool_context.discovery.as_ref().is_some_and(|d| {
                                            d.has_match(query)
                                                || d.lookup("tool_search", &input)
                                                    .is_ok_and(|hits| !hits.is_empty())
                                        })
                                });
                        let changed = tokio::select! {
                            biased;
                            _ = &mut stop => { interrupted = true; false }
                            changed = tool_context.mcp.resolve(&call.name, &call.arguments, fallback) => changed,
                        };
                        if changed {
                            let catalog = update_mcp(
                                &tool_context.mcp,
                                &mut model,
                                &tool_context.tools,
                                &mut tool_context.discovery,
                            );
                            if let Some((code, catalog)) = tool_context.code.as_mut().zip(catalog) {
                                code.catalog = catalog;
                            }
                        }
                    }
                    let mut tool = run_tool(
                        call,
                        &tool_context,
                        &mut stop,
                        if skipped {
                            &mut skipped
                        } else {
                            &mut interrupted
                        },
                        &mut sequence,
                        &emit,
                        false,
                    )
                    .await;
                    tool.collect(&mut accounting, &mut turn_tokens, &mut previews);
                    activated.extend(tool.activate);
                    context_changed |= tool.context_changed;
                    all_failed &= tool.failed;
                    records.push(tool.record);
                    fingerprints.push(tool.fingerprint);
                    outputs.push(tool.output);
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
                let state = pause.map(|_| {
                    if interrupted {
                        "uncertain"
                    } else {
                        "completed"
                    }
                });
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
                    focused_mcp = round.calls.len() == 1
                        && !goal_was_active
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
                            final_result =
                                finish(&data_home, &session_id, &turn_id, &[], Some("uncertain"))
                                    .map_err(|err| err.to_string())
                                    .and(Err(error));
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
            let state =
                if (result.is_ok() || limit_reached || stopped_by_policy) && final_result.is_ok() {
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
            emit(
                "turn/runtime",
                meter(&model, turn_tokens, checkpoint.window),
            );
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

// Both direct and nested calls pass through the same status, metering
// and preview handling. JSON is a wire representation, not the verdict.
struct ToolResult {
    failed: bool,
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

struct ToolContext<'a> {
    desktop_pending: desktop_task::Dispatch,
    capabilities: RuntimeCapabilities,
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

enum ToolError {
    Declined,
    Canceled,
    Failed(String),
}

#[cfg(test)]
mod budget_tests {
    use super::*;

    #[test]
    fn checkpoint_reminder_uses_hysteresis() {
        let mut reminder = CheckpointReminder::default();
        for (usage, expected) in [
            (749, false),
            (750, true),
            (890, false),
            (600, false),
            (760, false),
            (599, false),
            (810, true),
        ] {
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

impl ToolResult {
    fn collect(
        &mut self,
        events: &mut Vec<usage::Event>,
        tokens: &mut Tokens,
        previews: &mut Vec<String>,
    ) {
        events.extend(self.usage.take());
        events.append(&mut self.child_usage);
        tokens.add(std::mem::take(&mut self.extra_tokens));
        previews.extend(
            self.previews
                .drain(..)
                .take(2usize.saturating_sub(previews.len())),
        );
    }
}
