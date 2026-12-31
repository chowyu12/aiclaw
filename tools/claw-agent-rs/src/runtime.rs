use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, Ordering},
    },
};

use serde_json::{Value, json};
use tokio::sync::oneshot;

use crate::{
    agent_tools::files,
    app_config,
    app_server::handle_frame,
    approval::{Approvals, ComputerActivities, Policy, TurnApproval},
    attachments, audio, changes, channels, collaboration, computer, context, desktop_plugins, goal, mail, mcp,
    memory,
    providers::RoleModel,
    question::{Answer, Questions},
    queue, schedule, search,
    session_search::Searches,
    shell_sessions, skills,
    timeline::Timeline,
    turn::{self, Admission, Turn, TurnError},
};

pub(crate) type Notify = Arc<dyn Fn(Value) + Send + Sync>;
pub const MAX_ATTACHMENT_BYTES: usize = attachments::MAX_BYTES;
pub const MAX_AUDIO_BYTES: usize = audio::MAX_AUDIO_BYTES;

mod capabilities;
pub use capabilities::RuntimeCapabilities;
mod channel_reply;

/// Per-process CLI overrides. Never store these on resumed desktop sessions.
#[derive(Clone, Default)]
pub struct RunOptions {
    pub effort: Option<String>,
    pub summary: Option<String>,
    pub verbosity: Option<String>,
    pub service_tier: Option<String>,
    pub approval: Option<String>,
    pub web_search: Option<bool>,
    pub memory_reads: Option<bool>,
}

#[derive(Clone)]
pub struct Runtime {
    run_options: RunOptions,
    data_home: PathBuf,
    app_db: Option<PathBuf>,
    #[cfg(feature = "copilot")]
    copilot_enrollment: Arc<Mutex<Option<CopilotEnrollment>>>,
    attachments: Option<attachments::Store>,
    mobile_attachments: Option<attachments::mobile::Mobile>,
    mail: Option<mail::Settings>,
    desktop_mail: Option<mail::Desktop>,
    browser: Option<Arc<dyn crate::browser::BrowserHost>>,
    computer: Option<computer::Desktop>,
    channels: Option<channels::Store>,
    external_text: bool,
    mcp: Option<mcp::Config>,
    active: Arc<Mutex<HashMap<String, ActiveTurn>>>,
    code_worker: Option<PathBuf>,
    pub(crate) shells: Arc<shell_sessions::Pool>,
    pub(crate) collaboration: Arc<collaboration::Hub>,
    desktop_command_sandbox: Arc<RwLock<Option<bool>>>,
    code_states: Arc<Mutex<VecDeque<(String, crate::code_mode::State)>>>,
    admission: Arc<Mutex<()>>,
    approvals: Approvals,
    questions: Questions,
    configuration_cards: app_config::Cards,
    desktop_configuration: bool,
    schedules: Option<schedule::Store>,
    user_input: Arc<AtomicBool>,
    searches: Searches,
    skills: Option<skills::Store>,
    desktop_roles: Arc<RwLock<Option<Value>>>,
    desktop_chat_preferences: Arc<RwLock<Option<turn::DesktopChatPreferences>>>,
    protected_paths: Vec<PathBuf>,
    timeline: Timeline,
}

struct ActiveTurn {
    budget: turn::Ledger,
    turn_id: String,
    cancel: Option<oneshot::Sender<()>>,
    scheduled: VecDeque<String>,
    steering: Option<String>,
    stopped: Arc<AtomicBool>,
    computer_actions: Arc<ComputerActivities>,
    retired: Arc<AtomicBool>,
    goal_clock: Arc<goal::Clock>,
}

impl ActiveTurn {
    fn stop(&mut self) -> bool {
        self.stopped.store(true, Ordering::Release);
        self.scheduled.clear();
        let steering = self.steering.take().is_some();
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(());
            return true;
        }
        steering
    }
}

pub struct PendingTurn {
    turn: Option<Box<Turn>>,
    stop: Option<oneshot::Receiver<()>>,
    runtime: Runtime,
    session_id: String,
    schedule_run: bool,
    new_schedule_session: bool,
}

pub struct Dispatch {
    pub response: Option<Value>,
    pub shutdown: bool,
    pub pending: Option<PendingTurn>,
    pub queue_changed: Option<String>,
}

#[cfg(feature = "copilot")]
struct CopilotEnrollment {
    attempt: String,
    cancel: tokio::sync::watch::Sender<()>,
    device: Option<crate::chat_model::copilot::DeviceFlow>,
}

impl Runtime {
    pub fn new(data_home: PathBuf, app_db: Option<PathBuf>) -> Self {
        if let Err(error) = goal::pause_on_open(&data_home) {
            eprintln!("Failed to pause goals on startup: {error}");
        }
        Self {
            data_home,
            app_db,
            #[cfg(feature = "copilot")]
            copilot_enrollment: Arc::default(),
            attachments: None,
            mobile_attachments: None,
            mail: None,
            desktop_mail: None,
            browser: None,
            computer: None,
            channels: None,
            external_text: false,
            mcp: None,
            active: Arc::new(Mutex::new(HashMap::new())),
            code_worker: None,
            shells: Arc::default(),
            collaboration: Arc::default(),
            desktop_command_sandbox: Arc::default(),
            code_states: Arc::new(Mutex::new(VecDeque::new())),
            admission: Arc::new(Mutex::new(())),
            approvals: Approvals::default(),
            questions: Questions::default(),
            configuration_cards: app_config::Cards::default(),
            desktop_configuration: false,
            schedules: None,
            run_options: RunOptions::default(),
            user_input: Arc::new(AtomicBool::new(false)),
            searches: Searches::default(),
            skills: None,
            desktop_roles: Arc::new(RwLock::new(None)),
            desktop_chat_preferences: Arc::new(RwLock::new(None)),
            protected_paths: Vec::new(),
            timeline: Timeline::default(),
        }
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    pub fn with_code_worker(mut self, executable: PathBuf) -> Self {
        self.code_worker = Some(executable);
        self
    }

    fn expire_goal(
        &self,
        session: &str,
        turn_id: &str,
        clock: &goal::Clock,
        notify: &dyn Fn(Value),
    ) -> bool {
        let changed = {
            let _admission = self.admission.lock().unwrap();
            let mut active = self.active.lock().unwrap();
            let Some(turn) = active
                .get_mut(session)
                .filter(|turn| turn.turn_id == turn_id)
            else {
                return false;
            };
            if !clock.due() {
                return false;
            }
            match clock.account(&self.data_home, session, None, false, true) {
                Ok(Some(goal)) if goal.status == "budget_exhausted" => {
                    turn.stop();
                    Some(goal)
                }
                Err(error) => {
                    eprintln!("Failed to store goal timeout: {}", error.message);
                    turn.stop();
                    None
                }
                _ => None,
            }
        };
        if let Some(goal) = changed {
            notify(
                json!({"jsonrpc":"2.0","method":"session/workUpdated","params":{"sessionId":session,"goal":goal}}),
            );
            true
        } else {
            false
        }
    }

    pub fn with_attachment_root(mut self, root: PathBuf) -> Self {
        self.attachments = Some(attachments::Store::new(root));
        self
    }

    pub fn with_computer(mut self, host: Arc<dyn computer::ComputerHost>) -> Self {
        self.computer = self
            .app_db
            .clone()
            .map(|db| computer::Desktop::new(db, host));
        self
    }

    pub fn with_browser(mut self, host: Arc<dyn crate::browser::BrowserHost>) -> Self {
        self.browser = Some(host);
        self
    }

    pub fn with_mobile_attachments(mut self) -> Self {
        self.mobile_attachments = Some(attachments::mobile::Mobile::default());
        self
    }

    pub fn with_mobile_services(self) -> Self {
        let private_home = self.data_home.clone();
        self.with_live_timeline()
            .with_mobile_attachments()
            .with_mobile_mcp()
            .with_mobile_mail()
            .with_protected_paths(vec![private_home])
    }

    pub fn with_mobile_mail(mut self) -> Self {
        self.mail = self.app_db.clone().map(mail::Settings::new);
        self
    }

    pub fn with_desktop_mail(mut self) -> Self {
        self.desktop_mail = self.app_db.clone().map(mail::Desktop::new);
        self
    }

    pub fn with_desktop_channels(mut self) -> Result<Self, String> {
        if let Some(db) = &self.app_db {
            let store = channels::Store::new(db.clone());
            store.migrate_existing()?;
            self.channels = Some(store);
        }
        Ok(self)
    }

    pub fn with_live_timeline(self) -> Self {
        self.timeline.enable();
        self
    }

    pub fn with_user_input(self) -> Self {
        self.user_input.store(true, Ordering::Release);
        self
    }

    pub fn with_desktop_configuration(mut self) -> Self {
        self.desktop_configuration = true;
        self
    }

    pub fn with_schedules(mut self, path: PathBuf) -> Self {
        self.schedules = Some(schedule::Store::open(path));
        self
    }

    pub fn schedules_due(&self) -> Result<(Vec<String>, bool), String> {
        self.schedules
            .as_ref()
            .ok_or("定时任务未启用")?
            .due(chrono::Utc::now())
    }

    pub fn emit_schedules(&self, notify: &(dyn Fn(Value) + Sync)) {
        if let Some(store) = &self.schedules
            && let Ok(tasks) = store.list()
        {
            notify(json!({"jsonrpc":"2.0","method":"schedule/changed","params":{"tasks":tasks}}));
        }
    }

    pub fn run_schedule(
        &self,
        id: &str,
        automatic: bool,
        model: Value,
        default_workspace: &Path,
    ) -> Result<(String, PendingTurn), String> {
        let store = self.schedules.as_ref().ok_or("定时任务未启用")?;
        let run = store.claim(id, automatic, chrono::Utc::now())?;
        let result: Result<(String, PendingTurn), String> = (|| {
            let mut session = None;
            if let Some(previous) = run.previous() {
                let available = crate::session_store::is_active_root(&self.data_home, previous)
                    .map_err(|_| "无法读取原会话")?;
                if available {
                    session = Some(previous.to_owned());
                }
            }
            let new_session = session.is_none() && !run.followup();
            let session = match session {
                Some(session) => session,
                None if run.followup() => return Err("原会话不存在或已归档".into()),
                None => {
                    let workspace = if run.workspace().is_empty() {
                        default_workspace
                    } else {
                        Path::new(run.workspace())
                    };
                    let response = self.dispatch_local_request("session/start", json!({
                        "workdir":workspace, "model":model, "title":format!("⏰ {}", run.name()),
                        "enableAppConfig":false
                    }));
                    let result = local_result(&response)?;
                    result["sessionId"]
                        .as_str()
                        .ok_or("无法创建任务会话")?
                        .to_owned()
                }
            };
            store.bind(&run, &session, "")?;
            let mut scheduled_runtime = self.clone();
            scheduled_runtime.browser = None;
            scheduled_runtime.computer = None;
            scheduled_runtime.desktop_configuration = false;
            let mut dispatch = scheduled_runtime.dispatch_local_request(
                "turn/start",
                json!({
                    "sessionId":session,"text":run.prompt(),"requestId":run.id,"idleOnly":true,"scheduled":true
                }),
            );
            let receipt = local_result(&dispatch)?;
            let turn_id = receipt["turnId"].as_str().ok_or("任务没有启动")?;
            store.bind(&run, &session, turn_id)?;
            let mut pending = dispatch.pending.take().ok_or("任务没有启动")?;
            pending.schedule_run = true;
            pending.new_schedule_session = new_session;
            Ok((session, pending))
        })();
        if let Err(error) = &result {
            store.fail_start(&run, error);
        }
        result
    }

    fn dispatch_local_request(&self, method: &str, params: Value) -> Dispatch {
        self.dispatch(
            json!({"jsonrpc":"2.0","id":1,"method":method,"params":params})
                .to_string()
                .as_bytes(),
        )
    }

    pub fn with_skills(mut self, user_home: PathBuf, app_dir: PathBuf) -> Self {
        self.skills = Some(skills::Store::new(user_home, app_dir, self.app_db.clone()));
        self
    }

    pub fn open_skills_dir(&self) -> Result<PathBuf, String> {
        let dir = self.skills.as_ref().ok_or("技能目录未启用")?.personal_dir();
        std::fs::create_dir_all(&dir).map_err(|_| "无法创建技能目录")?;
        Ok(dir)
    }

    pub fn with_protected_paths(mut self, paths: Vec<PathBuf>) -> Self {
        self.protected_paths = paths;
        self
    }

    pub fn with_run_options(mut self, options: RunOptions) -> Self {
        self.run_options = options;
        self
    }

    pub fn with_cli_mcp_config(mut self, path: PathBuf) -> Self {
        self.mcp = Some(mcp::Config::cli(path, self.data_home.join("mcp-oauth.enc")));
        self
    }

    pub fn with_mcp_config(mut self, path: PathBuf) -> Self {
        let dir = self
            .app_db
            .as_deref()
            .and_then(std::path::Path::parent)
            .unwrap_or(&self.data_home);
        self.mcp = Some(
            mcp::Config::new(path, dir.join("mcp-oauth.enc")).with_plugins(self.app_db.clone()),
        );
        self
    }

    pub fn with_mobile_mcp(mut self) -> Self {
        if let Some(db) = &self.app_db {
            self.mcp = Some(mcp::Config::mobile(
                self.data_home.join("mcp-servers.json"),
                db.clone(),
            ));
        }
        self
    }

    pub fn stage_attachment(
        &self,
        session: &str,
        name: &str,
        bytes: &[u8],
    ) -> Result<Value, String> {
        self.attachments
            .as_ref()
            .ok_or("此客户端未配置附件目录")?
            .stage(session, name, bytes)
    }

    pub fn attachment_original(
        &self,
        session: &str,
        id: &str,
    ) -> Result<(String, Vec<u8>), String> {
        self.require_attachment_session(session)?;
        self.attachments
            .as_ref()
            .ok_or("此客户端未配置附件目录")?
            .original(session, id)
    }

    fn require_attachment_session(&self, session: &str) -> Result<(), String> {
        if crate::session_store::exists(&self.data_home, session).map_err(|_| "无法读取会话")?
        {
            Ok(())
        } else {
            Err("附件所属会话不存在".into())
        }
    }

    pub fn set_desktop_roles(&self, roles: Option<Value>) {
        *self.desktop_roles.write().unwrap() = roles.filter(Value::is_object);
    }

    pub fn set_desktop_command_sandbox(&self, enabled: bool) {
        if !crate::command_sandbox::SUPPORTED {
            return;
        }
        let mut current = self.desktop_command_sandbox.write().unwrap();
        if *current != Some(enabled) {
            self.shells.clear(false);
            *current = Some(enabled);
        }
    }

    pub(crate) fn with_command_sandbox<T>(
        &self,
        fallback: bool,
        action: impl FnOnce(bool) -> T,
    ) -> T {
        let current = self.desktop_command_sandbox.read().unwrap();
        action(crate::command_sandbox::SUPPORTED && current.unwrap_or(fallback))
    }

    pub fn set_desktop_chat_preferences(&self, code_mode: bool, english: bool) {
        *self.desktop_chat_preferences.write().unwrap() =
            Some(turn::DesktopChatPreferences { code_mode, english });
    }

    pub fn stage_audio(&self, name: &str, encoded: &str) -> Result<String, String> {
        audio::stage(&self.data_home, name, audio::decode(encoded)?)
    }

    pub async fn transcribe_voice(&self, wav: Vec<u8>) -> Result<String, String> {
        let recording = audio::Audio::validated(wav, "wav")?;
        let model = self
            .desktop_roles
            .read()
            .unwrap()
            .as_ref()
            .and_then(|roles| RoleModel::configured(&roles["stt"]))
            .ok_or("未配置听写模型")?;
        self.transcribe_recording(model, recording).await
    }

    pub async fn transcribe_mobile_voice(
        &self,
        encoded: &str,
        provider_id: i64,
        model: &str,
    ) -> Result<String, String> {
        const RECORDING_LIMIT: usize = 2 * 1024 * 1024;
        if encoded.len() > RECORDING_LIMIT.div_ceil(3) * 4 {
            return Err("录音超过 2 MiB".into());
        }
        let model = RoleModel::configured(&json!({"providerId": provider_id, "model": model}))
            .ok_or("未配置听写模型")?;
        let bytes = audio::decode(encoded)?;
        if bytes.len() > RECORDING_LIMIT {
            return Err("录音超过 2 MiB".into());
        }
        let recording = audio::Audio::validated(bytes, "m4a")?;
        self.transcribe_recording(model, recording).await
    }

    async fn transcribe_recording(
        &self,
        model: RoleModel,
        recording: audio::Audio,
    ) -> Result<String, String> {
        let database = self.app_db.clone().ok_or("模型渠道数据库不可用")?;
        let service =
            tokio::task::spawn_blocking(move || audio::Service::for_role(&model, &database))
                .await
                .map_err(|_| "语音渠道不可用")??;
        service.transcribe(recording).await
    }

    fn turn_services(&self) -> turn::Services<'_> {
        turn::Services {
            capabilities: self.capabilities(),
            run_options: self.run_options.clone(),
            attachments: self.attachments.as_ref(),
            mail: self.mail.as_ref(),
            desktop_mail: self.desktop_mail.as_ref(),
            mobile_workspace_media: self.mobile_attachments.is_some(),
            skills: self.skills.as_ref(),
            desktop_roles: self.desktop_roles.read().unwrap().clone(),
            desktop_chat_preferences: *self.desktop_chat_preferences.read().unwrap(),
            user_input: self.user_input.load(Ordering::Acquire),
            desktop_configuration: self.desktop_configuration,
            schedules: self.schedules.as_ref(),
            protected_paths: &self.protected_paths,
            external_text: self.external_text,
            browser: self.browser.as_ref(),
            computer: self.computer.as_ref(),
        }
    }

    pub fn set_desktop_policy(&self, value: &str) -> Result<(), String> {
        self.approvals.desktop_policy(Policy::parse(value)?);
        Ok(())
    }

    pub fn memory_import(&self, selected: &std::path::Path) -> Result<Value, String> {
        memory::import(&self.data_home, self.app_db.as_deref(), selected)
    }

    #[cfg(feature = "copilot")]
    pub async fn connect_copilot_provider(&self, params: Value) -> Result<Value, String> {
        use crate::chat_model::copilot::{self, Enrollment};

        let db = self.app_db.as_deref().ok_or("模型服务配置库未启用")?;
        let phase = params["phase"].as_str().unwrap_or_default();
        let existing = params["providerId"].as_i64();
        let save = |account: Value, models: Vec<String>| {
            let login = account["login"].as_str().ok_or("无法确认 GitHub Copilot 账号")?;
            let mut changes = json!({
                "name":format!("GitHub Copilot · {login}"), "type":"github-copilot",
                "baseUrl":"https://api.githubcopilot.com", "apiProtocol":"chat-completions",
                "apiKey":account.to_string(), "models":models
            });
            if let Some(id) = existing { changes["id"] = json!(id); }
            crate::providers::mutations::save_account_provider(db, changes, existing.is_some())
                .map(|provider| json!({"provider":provider}))
        };
        if phase == "refresh" {
            let account = crate::providers::copilot_account(db, existing.ok_or("无效的模型服务 ID")?)?;
            let (account, models) = copilot::account_models(&account).await?;
            return save(account, models);
        }
        if existing.is_some() { return Err("无效的 Copilot 授权操作".into()); }
        let attempt = params["attempt"].as_str()
            .filter(|id| uuid::Uuid::parse_str(id).is_ok())
            .ok_or("无效的 Copilot 授权请求")?.to_owned();
        let clear = || {
            let mut slot = self.copilot_enrollment.lock().unwrap();
            if slot.as_ref().is_some_and(|state| state.attempt == attempt) { slot.take(); }
        };
        match phase {
            "begin" => {
                let (cancel, mut cancelled) = tokio::sync::watch::channel(());
                {
                    let mut slot = self.copilot_enrollment.lock().unwrap();
                    if slot.is_some() { return Err("已有 GitHub Copilot 登录正在进行".into()); }
                    *slot = Some(CopilotEnrollment { attempt: attempt.clone(), cancel, device: None });
                }
                let result = tokio::select! {
                    biased;
                    _ = cancelled.changed() => Err("GitHub Copilot 登录已取消".into()),
                    result = copilot::begin() => result,
                };
                match result {
                    Ok(Enrollment::Device { code, flow }) => {
                        let mut slot = self.copilot_enrollment.lock().unwrap();
                        let state = slot.as_mut().filter(|state| state.attempt == attempt)
                            .ok_or("GitHub Copilot 登录已取消")?;
                        state.device = Some(flow);
                        let slot = self.copilot_enrollment.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(std::time::Duration::from_secs(900)).await;
                            let mut slot = slot.lock().unwrap();
                            if slot.as_ref().is_some_and(|state| state.attempt == attempt) { slot.take(); }
                        });
                        Ok(json!({"deviceCode":code}))
                    }
                    result => {
                        clear();
                        let Enrollment::Existing(account, models) = result? else { unreachable!() };
                        save(account, models)
                    }
                }
            }
            "finish" => {
                let (flow, mut cancelled) = {
                    let mut slot = self.copilot_enrollment.lock().unwrap();
                    let state = slot.as_mut().filter(|state| state.attempt == attempt)
                        .ok_or("GitHub Copilot 登录已取消或过期")?;
                    (state.device.take().ok_or("GitHub Copilot 登录尚未就绪")?, state.cancel.subscribe())
                };
                let result = tokio::select! {
                    biased;
                    _ = cancelled.changed() => Err("GitHub Copilot 登录已取消".into()),
                    result = flow.finish(params["allowPlaintext"] == true) => result,
                };
                clear();
                let (account, models) = result?;
                save(account, models)
            }
            "cancel" => {
                clear();
                Ok(Value::Null)
            }
            _ => Err("无效的 Copilot 授权操作".into()),
        }
    }

    pub async fn connect_chatgpt_provider(
        &self,
        params: Value,
        open_browser: impl FnOnce(&str) -> Result<(), String>,
    ) -> Result<Value, String> {
        let db = self.app_db.as_deref().ok_or("模型服务配置库未启用")?;
        crate::providers::chatgpt::connect_provider(db, &params, open_browser).await
    }

    pub async fn disconnect_chatgpt_provider(&self, id: i64) -> Result<Value, String> {
        let db = self.app_db.as_deref().ok_or("模型服务配置库未启用")?;
        crate::providers::chatgpt::disconnect_provider(db, id).await
    }

    pub async fn diagnose_provider_network(&self, id: i64, model: &str) -> String {
        crate::providers::diagnose(self.app_db.clone(), id, model).await
    }

    pub fn workspace_open_target(
        &self,
        session: &str,
        path: &str,
    ) -> Result<(PathBuf, bool), String> {
        files::open_target(&self.data_home, self.app_db.as_deref(), session, path).or_else(|error| {
            if self.desktop_configuration && Path::new(path).is_absolute() {
                changes::open_external_output(&self.data_home, self.app_db.as_deref(), &self.protected_paths, session, path)
            } else {
                Err(error)
            }
        })
    }

    pub fn command_workspace(&self, session: &str) -> Result<PathBuf, String> {
        let workspace = files::session_workdir(&self.data_home, session)?;
        if workspace.trim().is_empty() {
            return std::env::home_dir().ok_or_else(|| "无法读取用户目录".into());
        }
        std::fs::canonicalize(workspace)
            .ok()
            .filter(|path| path.is_dir())
            .ok_or_else(|| "无法访问会话工作区".into())
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    pub async fn workspace_git(&self, session: String, request: Value) -> Result<Value, String> {
        let home = self.data_home.clone();
        let app_db = self.app_db.clone();
        let workspace = tokio::task::spawn_blocking(move || {
            files::session_workspace(&home, app_db.as_deref(), &session)
        })
        .await
        .map_err(|_| "无法读取会话工作区")??;
        match workspace {
            Some(workspace) => crate::agent_tools::git_review::review(workspace, &request).await,
            None => Ok(json!({"kind":"no-repo"})),
        }
    }

    /// Stop running turns only while they are using or awaiting approval for a computer tool.
    pub fn interrupt_computer(&self) -> Vec<String> {
        self.active
            .lock()
            .unwrap()
            .iter_mut()
            .filter_map(|(session, turn)| {
                if !turn.computer_actions.is_empty() && turn.stop() {
                    Some(session.clone())
                } else {
                    None
                }
            })
            .collect()
    }

    pub fn computer_status(&self) -> Value {
        let mode = self
            .computer
            .as_ref()
            .map_or("stopped", computer::Desktop::mode);
        let active = if mode == "ready" {
            self.active.lock().unwrap().iter()
                .filter(|(_, turn)| !turn.stopped.load(Ordering::Acquire)
                    && !turn.retired.load(Ordering::Acquire))
                .filter_map(|(session, turn)| {
                    turn.computer_actions.current().map(|activity| (session, turn, activity))
                })
                .max_by(|(left_id, _, left), (right_id, _, right)| {
                    left.phase.cmp(&right.phase).then_with(|| right_id.cmp(left_id))
                })
                .map(|(session, turn, activity)| {
                    let mut state = json!(activity);
                    state["sessionId"] = json!(session);
                    state["turnId"] = json!(turn.turn_id);
                    state
                })
        } else {
            None
        };
        json!({
            "mode":mode,"active":active,"watching":0,
        })
    }

    pub fn control_computer(&self, action: &str) -> Result<Vec<String>, String> {
        let host = self.computer.as_ref().ok_or("当前桌面不支持电脑操作")?;
        host.control(action)?;
        Ok(if action == "resume" {
            Vec::new()
        } else {
            self.interrupt_computer()
        })
    }

    pub async fn active_computer_window_bounds(
        &self,
        pid: u32,
        window: u32,
    ) -> Option<computer::WindowFrame> {
        let status = self.computer_status();
        let active = &status["active"];
        if active["pid"] != pid || active["windowId"] != window || active["phase"] == "awaitingApproval" {
            return None;
        }
        self.computer.as_ref()?.window_bounds(pid, window).await
    }

    pub fn desktop_english(&self) -> bool {
        self.desktop_chat_preferences.read().unwrap().is_none_or(|prefs| prefs.english)
    }

    pub async fn computer_diagnostics(&self) -> Result<Value, String> {
        if let Some(host) = &self.computer {
            host.diagnostics().await
        } else {
            Ok(
                json!({"available":false,"accessibility":null,"screenCapture":null,"toolCount":0,"message":"当前桌面不支持电脑操作"}),
            )
        }
    }

    pub fn interrupt_all(&self) {
        self.searches.shutdown();
        if let Some(channels) = &self.channels {
            channels.stop();
        }
        let _admission = self.admission.lock().unwrap();
        for turn in self.active.lock().unwrap().values_mut() {
            turn.stop();
        }
        self.shells.clear(true);
        if let Some(mcp) = &self.mcp {
            mcp.shutdown();
        }
    }

    /// Catalog HTTP requests run separately from turn admission and interruption.
    pub fn model_catalog_request(
        &self,
        line: &[u8],
    ) -> Option<impl Future<Output = Value> + Send + 'static> {
        let frame = serde_json::from_slice::<Value>(line).ok()?;
        let method = match frame["method"].as_str()? {
            method @ ("provider/models" | "provider/autoMark" | "provider/discover") => {
                method.to_owned()
            }
            _ => return None,
        };
        let id = frame
            .get("id")
            .filter(|id| id.is_i64() || id.is_string())?
            .clone();
        let params = frame["params"].clone();
        let app_db = self.app_db.clone();
        Some(async move {
            let result = if method == "provider/discover" {
                crate::providers::discover(params).await
            } else {
                let Some(provider) = params["id"].as_i64().filter(|id| *id > 0) else {
                    return failure(&id, -32602, "无效的模型服务 ID");
                };
                if method == "provider/autoMark" {
                    crate::providers::auto_mark(app_db, provider).await
                } else {
                    crate::providers::fetch(app_db, provider).await
                }
            };
            match result {
                Ok(result) => reply(&id, result),
                Err(message) => failure(&id, -32603, &message),
            }
        })
    }

    pub fn background_request(
        &self,
        line: &[u8],
        emit: Notify,
    ) -> Option<std::pin::Pin<Box<dyn Future<Output = Value> + Send>>> {
        if let Some(request) = self.model_catalog_request(line) {
            return Some(Box::pin(request));
        }
        if let Some(request) = self.audio_stage_request(line) {
            return Some(Box::pin(request));
        }
        if let Some(request) = self.session_search_request(line, emit) {
            return Some(Box::pin(request));
        }
        if let Some(request) = self.search_probe_request(line) {
            return Some(Box::pin(request));
        }
        if let Some(request) = self.configuration_request(line, None) {
            return Some(Box::pin(request));
        }
        if let Some(request) = self.mcp_probe_request(line) {
            return Some(Box::pin(request));
        }
        if let Some(request) = self.mobile_mcp_request(line) {
            return Some(Box::pin(request));
        }
        if let Some(request) = self.mobile_mail_request(line) {
            return Some(Box::pin(request));
        }
        if let Some(request) = self.desktop_mail_probe(line) {
            return Some(Box::pin(request));
        }
        if let Some(request) = self.wechat_login_request(line) {
            return Some(Box::pin(request));
        }
        self.mcp_oauth_request(line)
            .map(|request| Box::pin(request) as _)
    }

    fn audio_stage_request(
        &self,
        line: &[u8],
    ) -> Option<impl Future<Output = Value> + Send + 'static + use<>> {
        if !self.desktop_configuration {
            return None;
        }
        let frame: Value = serde_json::from_slice(line).ok()?;
        if frame["method"] != "audio/stage" {
            return None;
        }
        let id = frame.get("id").filter(|id| id.is_i64() || id.is_string())?.clone();
        let runtime = self.clone();
        Some(async move {
            let (Some(name), Some(data)) = (frame["params"]["name"].as_str(), frame["params"]["data"].as_str()) else {
                return failure(&id, -32602, "缺少音频名称或数据");
            };
            let name = name.to_owned();
            let data = data.to_owned();
            match tokio::task::spawn_blocking(move || runtime.stage_audio(&name, &data)).await {
                Ok(Ok(token)) => reply(&id, json!({"token":token})),
                Ok(Err(error)) => failure(&id, -32602, &error),
                Err(_) => failure(&id, -32603, "无法保存音频附件"),
            }
        })
    }

    fn mobile_mail_request(
        &self,
        line: &[u8],
    ) -> Option<impl Future<Output = Value> + Send + 'static + use<>> {
        let settings = self.mail.clone()?;
        let frame: Value = serde_json::from_slice(line).ok()?;
        let method = frame["method"].as_str()?;
        if !matches!(
            method,
            "mobile/mail/list"
                | "mobile/mail/save"
                | "mobile/mail/select"
                | "mobile/mail/delete"
                | "mobile/mail/test"
        ) {
            return None;
        }
        let id = frame
            .get("id")
            .filter(|id| id.is_i64() || id.is_string())?
            .clone();
        let method = method.to_owned();
        let params = frame["params"].clone();
        Some(async move {
            match settings.request(&method, params).await {
                Ok(result) => reply(&id, result),
                Err(error) => failure(&id, -32603, &error),
            }
        })
    }

    pub fn wechat_login_request(
        &self,
        line: &[u8],
    ) -> Option<impl Future<Output = Value> + Send + 'static + use<>> {
        let channels = self.channels.clone()?;
        let frame: Value = serde_json::from_slice(line).ok()?;
        let method = frame["method"].as_str()?;
        if !matches!(method, "wechat/loginStart" | "wechat/loginPoll") {
            return None;
        }
        let id = frame
            .get("id")
            .filter(|id| id.is_i64() || id.is_string())?
            .clone();
        let method = method.to_owned();
        let params = frame["params"].clone();
        Some(async move {
            match channels.wechat_login(&method, params).await {
                Ok(result) => reply(&id, result),
                Err(error) => failure(&id, -32603, &error),
            }
        })
    }

    pub fn desktop_mail_probe(
        &self,
        line: &[u8],
    ) -> Option<impl Future<Output = Value> + Send + 'static + use<>> {
        let settings = self.desktop_mail.clone()?;
        let frame: Value = serde_json::from_slice(line).ok()?;
        if frame["method"] != "plugin/emailTest" {
            return None;
        }
        let id = frame
            .get("id")
            .filter(|id| id.is_i64() || id.is_string())?
            .clone();
        let params = frame["params"].clone();
        Some(async move {
            match settings.test(params).await {
                Ok(result) => reply(&id, result),
                Err(error) => failure(&id, -32602, &error),
            }
        })
    }

    pub fn dispatch(&self, line: &[u8]) -> Dispatch {
        if let Ok(frame) = serde_json::from_slice::<Value>(line) {
            return self.dispatch_frame(line, &frame);
        }
        self.dispatch_base(line)
    }

    /// Write a snapshot through the host's live event transport. The callback
    /// must write or enqueue the frame synchronously without calling Runtime.
    pub fn write_timeline_snapshot(&self, line: &[u8], sink: &dyn Fn(Value)) -> bool {
        let Ok(frame) = serde_json::from_slice::<Value>(line) else {
            return false;
        };
        if frame["method"] != "session/snapshot" {
            return false;
        }
        let Some(id) = frame.get("id").filter(|id| id.is_i64() || id.is_string()) else {
            return false;
        };
        if let Some(session) = frame["params"]["sessionId"]
            .as_str()
            .filter(|id| !id.is_empty())
            && self.timeline.enabled()
        {
            self.timeline.write_snapshot(
                &self.data_home,
                session,
                id,
                &self.approvals,
                self.mobile_attachments.as_ref(),
                sink,
            );
        } else {
            sink(failure(id, -32602, "invalid timeline snapshot request"));
        }
        true
    }

    pub fn session_search_request(
        &self,
        line: &[u8],
        emit: Notify,
    ) -> Option<impl Future<Output = Value> + Send + 'static + use<>> {
        let frame = serde_json::from_slice::<Value>(line).ok()?;
        if frame["method"] != "session/search" {
            return None;
        }
        let id = frame
            .get("id")
            .filter(|id| id.is_i64() || id.is_string())?
            .clone();
        let params = &frame["params"];
        let parse = |name: &str, limit: usize| match params.get(name) {
            None => Ok(String::new()),
            Some(value) if value.is_null() => Ok(String::new()),
            Some(value) => value
                .as_str()
                .filter(|text| text.len() <= limit)
                .map(str::to_owned)
                .ok_or("会话搜索参数无效"),
        };
        let request = parse("requestId", 128).and_then(|request_id| {
            let keyword = parse("keyword", 1024)?;
            let search = self.searches.start(&request_id)?;
            Ok((request_id, keyword, search))
        });
        let home = self.data_home.clone();
        Some(async move {
            let (request_id, keyword, search) = match request {
                Ok(request) => request,
                Err(error) => return failure(&id, -32602, error),
            };
            match search.run(home, request_id, keyword, emit).await {
                Ok(value) => reply(&id, value),
                Err(error) => failure(&id, -32603, error),
            }
        })
    }

    pub fn search_probe_request(
        &self,
        line: &[u8],
    ) -> Option<impl Future<Output = Value> + Send + 'static + use<>> {
        let frame = serde_json::from_slice::<Value>(line).ok()?;
        if frame["method"] != "search/test" {
            return None;
        }
        let id = frame
            .get("id")
            .filter(|id| id.is_i64() || id.is_string())?
            .clone();
        let params = frame["params"].clone();
        let app_db = self.app_db.clone();
        Some(async move {
            let Some(path) = app_db else {
                return failure(&id, -32603, "搜索引擎配置库未启用");
            };
            match search::test(&path, params).await {
                Ok(value) => reply(&id, value),
                Err(error) => failure(&id, -32603, &error),
            }
        })
    }

    pub(crate) fn active_configuration_turn(&self, card: &Value) -> bool {
        let Some(session) = card["sessionId"].as_str() else {
            return false;
        };
        self.active.lock().unwrap().get(session).is_some_and(|turn| {
            card["turnId"] == turn.turn_id
                && !turn.stopped.load(Ordering::Acquire)
                && !turn.retired.load(Ordering::Acquire)
        })
    }

    pub(crate) fn configuration_cards(&self) -> &app_config::Cards {
        &self.configuration_cards
    }

    pub(crate) fn mcp_for_card(&self) -> Option<&mcp::Config> {
        self.mcp.as_ref()
    }

    pub(crate) fn configuration_plugin(&self, method: &str, params: Value) -> Result<Value, String> {
        let response = self.dispatch_local_request(method, params);
        local_result(&response).cloned()
    }

    pub(crate) fn save_plugin_card_fields(
        &self,
        uuid: &str,
        connection: &str,
        changes: &[(&str, &str)],
    ) -> Result<(), String> {
        if changes.is_empty() {
            return Ok(());
        }
        if let Some(channels) = &self.channels
            && channels.set_many(uuid, connection, changes)?
        {
            return Ok(());
        }
        let db = self.app_db.as_deref().ok_or("插件配置库未启用")?;
        desktop_plugins::settings::set_many(db, uuid, connection, changes)
    }

    pub(crate) async fn test_mail_card(
        &self,
        uuid: &str,
        enable: bool,
        card: Value,
    ) -> Result<bool, String> {
        let mail = self.desktop_mail.as_ref().ok_or("插件配置库未启用")?;
        let runtime = self.clone();
        mail.test_from_card(uuid, enable, move || runtime.active_configuration_turn(&card)).await
    }

    pub(crate) fn save_mail_card(&self, params: Value) -> Result<Value, String> {
        self.desktop_mail.as_ref().ok_or("插件配置库未启用")?.save_from_card(params)
    }

    pub fn configuration_request(
        &self,
        line: &[u8],
        open_authorization: Option<fn(&str) -> Result<(), String>>,
    ) -> Option<impl Future<Output = Value> + Send + 'static + use<>> {
        let frame = serde_json::from_slice::<Value>(line).ok()?;
        if !self.desktop_configuration || frame["method"] != "configuration/respond" {
            return None;
        }
        let id = frame["params"]["id"].as_str()?.to_owned();
        let card = self.configuration_cards.snapshot(&id)?;
        let category = card["category"].as_str()?.to_owned();
        if !matches!(category.as_str(), "search" | "email" | "plugin" | "mcp") {
            return None;
        }
        let request = frame.get("id").filter(|id| id.is_i64() || id.is_string())?.clone();
        let params = frame["params"].clone();
        let runtime = self.clone();
        Some(async move {
            let result = if category == "mcp" {
                app_config::mcp_card::respond(runtime, id, params, open_authorization).await
            } else if category == "search" {
                let Some(db) = runtime.app_db.clone() else {
                    return failure(&request, -32603, "搜索引擎配置库未启用");
                };
                app_config::search_card::respond(
                    db, runtime.configuration_cards.clone(), id, params,
                    move |card| runtime.active_configuration_turn(card),
                ).await
            } else {
                app_config::plugin_card::respond(runtime, id, params).await
            };
            match result {
                Ok(text) => reply(&request, json!({"text":text})),
                Err(error) => failure(&request, -32602, &error),
            }
        })
    }

    pub fn mcp_probe_request(
        &self,
        line: &[u8],
    ) -> Option<impl Future<Output = Value> + Send + 'static + use<>> {
        let frame = serde_json::from_slice::<Value>(line).ok()?;
        if frame["method"] != "mcp/probe" {
            return None;
        }
        let id = frame
            .get("id")
            .filter(|id| id.is_i64() || id.is_string())?
            .clone();
        let params = frame["params"].clone();
        let config = self.mcp.clone();
        Some(async move {
            let Some(config) = config else {
                return failure(&id, -32602, "缺少 MCP 服务 ID 或配置");
            };
            if config.is_mobile() && params["server"].is_object() {
                reply(&id, config.mobile_probe(params["server"].clone()).await)
            } else if let Some(server) = params["id"].as_str() {
                reply(&id, config.probe(server).await)
            } else {
                failure(&id, -32602, "缺少 MCP 服务 ID 或配置")
            }
        })
    }

    fn mobile_mcp_request(
        &self,
        line: &[u8],
    ) -> Option<impl Future<Output = Value> + Send + 'static + use<>> {
        let config = self.mcp.clone().filter(mcp::Config::is_mobile)?;
        let frame: Value = serde_json::from_slice(line).ok()?;
        let method = frame["method"].as_str()?;
        if !matches!(
            method,
            "mobile/mcp/catalog"
                | "mobile/mcp/test"
                | "mobile/mcp/save"
                | "mobile/mcp/toggle"
                | "mobile/mcp/delete"
        ) {
            return None;
        }
        let id = frame
            .get("id")
            .filter(|id| id.is_i64() || id.is_string())?
            .clone();
        let method = method.to_owned();
        let params = frame["params"].clone();
        Some(async move {
            match config.mobile_request(&method, params).await {
                Ok(result) => reply(&id, result),
                Err(error) => failure(&id, -32603, &error),
            }
        })
    }

    pub fn mcp_oauth_request(
        &self,
        line: &[u8],
    ) -> Option<impl Future<Output = Value> + Send + 'static + use<>> {
        let frame = serde_json::from_slice::<Value>(line).ok()?;
        let method = frame["method"].as_str()?;
        if !matches!(
            method,
            "mcp/oauth/login" | "mcp/oauth/status" | "mcp/oauth/logout"
        ) {
            return None;
        }
        let method = method.to_owned();
        let id = frame
            .get("id")
            .filter(|id| id.is_i64() || id.is_string())?
            .clone();
        let params = frame["params"].clone();
        let config = self.mcp.clone();
        Some(async move {
            let Some(config) = config else {
                return failure(&id, -32602, "MCP 服务配置不可用");
            };
            match config.oauth_request(&method, params).await {
                Ok(result) => reply(&id, result),
                Err(error) => failure(&id, -32603, &error),
            }
        })
    }

    pub fn cancel_mcp_oauth(&self, url: &str) {
        if let Some(config) = &self.mcp {
            config.cancel_oauth(url);
        }
    }

    fn dispatch_frame(&self, line: &[u8], frame: &Value) -> Dispatch {
        if frame.get("method").is_none()
            && let Some(attachments) = &self.mobile_attachments
            && let Some(id) = frame["id"]
                .as_str()
                .filter(|id| id.starts_with("attachment_"))
        {
            attachments.respond(id, frame);
            return Dispatch {
                response: None,
                shutdown: false,
                pending: None,
                queue_changed: None,
            };
        }
        if frame.get("method").is_none()
            && let Some(id) = frame["id"]
                .as_str()
                .filter(|id| id.starts_with("question_"))
        {
            let response = frame
                .get("result")
                .and_then(|value| serde_json::from_value::<Answer>(value.clone()).ok());
            self.questions.respond(id, response);
            return Dispatch {
                response: None,
                shutdown: false,
                pending: None,
                queue_changed: None,
            };
        }
        if frame.get("method").is_none()
            && let Some(id) = frame["id"]
                .as_str()
                .filter(|id| id.starts_with("approval_"))
        {
            self.approvals
                .respond(id, frame["result"]["approved"] == true, &frame["result"]["scope"]);
            return Dispatch {
                response: None,
                shutdown: false,
                pending: None,
                queue_changed: None,
            };
        }
        if let Some(method) = frame["method"].as_str()
            && let Some(id) = frame.get("id").filter(|id| id.is_i64() || id.is_string())
        {
            let params = &frame["params"];
            let session = params["sessionId"].as_str().unwrap_or("");
            match method {
                "channel/status"
                | "channel/bindings"
                | "channel/authorize"
                | "channel/revoke"
                | "channel/connectionCreate"
                | "channel/connectionRename"
                | "channel/connectionDelete"
                    if let Some(store) = &self.channels =>
                {
                    return answer(match store.request(method, params) {
                        Ok(value) => reply(id, value),
                        Err(error) => failure(id, -32602, &error),
                    });
                }
                "plugin/list"
                | "plugin/contributions"
                | "plugin/config"
                | "plugin/setConfig"
                | "plugin/saveEmail"
                | "plugin/install"
                | "plugin/delete"
                | "plugin/toggle"
                    if let Some(mail) = &self.desktop_mail =>
                {
                    let result = (|| {
                        let db = self.app_db.as_deref().ok_or("插件配置库未启用")?;
                        match method {
                            "plugin/list" => {
                                let mut result = mail.request(method, params.clone())?;
                                if let Some(plugins) = result["plugins"].as_array_mut() {
                                    if let Some(channels) = &self.channels {
                                        plugins.extend(channels.views()?);
                                    }
                                    if let Some(computer) = &self.computer {
                                        plugins.push(computer.view()?);
                                    }
                                    plugins.extend(desktop_plugins::Installed::read(db)?.list());
                                }
                                Ok(result)
                            }
                            "plugin/contributions" => {
                                let mut contributions = desktop_plugins::Installed::read(db)?
                                    .contributions(mail.mailbox().is_some());
                                contributions["computerUse"] = json!(
                                    self.computer
                                        .as_ref()
                                        .is_some_and(computer::Desktop::enabled)
                                );
                                Ok(contributions)
                            }
                            "plugin/install" => {
                                let path = params["path"].as_str().ok_or("缺少插件目录")?;
                                desktop_plugins::install(db, Path::new(path))
                            }
                            "plugin/delete" => {
                                let uuid = params["uuid"].as_str().ok_or("缺少插件 ID")?;
                                match &self.mcp {
                                    Some(config) => config.remove_plugin(db, uuid)?,
                                    None => desktop_plugins::remove(db, uuid)?,
                                }
                                Ok(json!({"ok":true}))
                            }
                            "plugin/toggle" => {
                                let uuid = params["uuid"].as_str().ok_or("缺少插件 ID")?;
                                let enabled =
                                    params["enabled"].as_bool().ok_or("缺少插件启停状态")?;
                                if let Some(computer) = &self.computer
                                    && computer.owns(uuid)?
                                {
                                    computer.toggle(uuid, enabled)?;
                                    return Ok(json!({"ok":true}));
                                }
                                if let Some(channels) = &self.channels
                                    && channels.toggle(uuid, enabled)?
                                {
                                    return Ok(json!({"ok":true}));
                                }
                                let changed = match &self.mcp {
                                    Some(config) => config.toggle_plugin(db, uuid, enabled)?,
                                    None => desktop_plugins::toggle(db, uuid, enabled)?,
                                };
                                if changed {
                                    return Ok(json!({"ok":true}));
                                }
                                mail.request(method, params.clone())
                            }
                            "plugin/config" => {
                                let uuid = params["uuid"].as_str().ok_or("缺少插件 ID")?;
                                let connection = params["connectionId"].as_str().unwrap_or("");
                                if let Some(computer) = &self.computer
                                    && computer.owns(uuid)?
                                {
                                    return Ok(json!({"fields":[]}));
                                }
                                if let Some(channels) = &self.channels
                                    && let Some(fields) = channels.fields(uuid, connection)?
                                {
                                    return Ok(fields);
                                }
                                match desktop_plugins::settings::read(db, uuid, connection)? {
                                    Some(fields) => Ok(fields),
                                    None => mail.request(method, params.clone()),
                                }
                            }
                            "plugin/setConfig" => {
                                let uuid = params["uuid"].as_str().ok_or("缺少插件 ID")?;
                                let connection = params["connectionId"].as_str().unwrap_or("");
                                let key = params["key"].as_str().ok_or("缺少插件配置项")?;
                                let value = params["value"].as_str().ok_or("缺少插件配置值")?;
                                if let Some(channels) = &self.channels
                                    && channels.set(uuid, connection, key, value)?
                                {
                                    return Ok(json!({}));
                                }
                                desktop_plugins::settings::set(db, uuid, connection, key, value)?;
                                Ok(json!({}))
                            }
                            _ => mail.request(method, params.clone()),
                        }
                    })();
                    return answer(match result {
                        Ok(result) => reply(id, result),
                        Err(error) => failure(id, -32602, &error),
                    });
                }
                "initialize" => {
                    if params["capabilities"]["userInput"] == true {
                        self.user_input.store(true, Ordering::Release);
                    }
                    if params["liveTimeline"] == true {
                        self.timeline.enable();
                    }
                    return self.dispatch_base(line);
                }
                "memory/read" | "memory/save" => {
                    let result = (|| {
                        let needs_workspace = !session.is_empty()
                            && (method == "memory/read" || params["scope"] == "workspace");
                        let workspace = if needs_workspace {
                            crate::session_store::active_workdir(&self.data_home, session)
                                .map_err(|_| "无法读取会话工作区")?
                                .ok_or("找不到记忆所属的会话")?
                        } else {
                            String::new()
                        };
                        let memory = memory::Access::new(
                            &self.data_home,
                            self.app_db.as_deref(),
                            &workspace,
                        );
                        if method == "memory/read" {
                            memory.documents()
                        } else {
                            let input = serde_json::from_value(params.clone())
                                .map_err(|_| "记忆保存参数无效")?;
                            memory.save(input).map(|document| json!(document))
                        }
                    })();
                    return answer(match result {
                        Ok(value) => reply(id, value),
                        Err(error) => failure(id, -32602, &error),
                    });
                }
                "skills/list" | "skills/toggle" | "skills/remove" => {
                    let result = (|| {
                        let store = self.skills.as_ref().ok_or("技能目录未启用")?;
                        let workdir = crate::session_store::workdir(&self.data_home, session)
                            .map_err(|_| "无法读取会话工作区")?
                            .unwrap_or_default();
                        match method {
                            "skills/list" => store.list(&workdir),
                            "skills/toggle" | "skills/remove" => {
                                let skill_id = params["id"].as_str().ok_or("缺少技能 ID")?;
                                let enabled = if method == "skills/toggle" {
                                    Some(params["enabled"].as_bool().ok_or("缺少技能启停状态")?)
                                } else {
                                    None
                                };
                                store.mutate(&workdir, skill_id, enabled)
                            }
                            _ => unreachable!(),
                        }
                    })();
                    return answer(match result {
                        Ok(value) => reply(id, value),
                        Err(error) => failure(id, -32602, &error),
                    });
                }
                "session/search/cancel" => {
                    let Some(request_id) = params["requestId"]
                        .as_str()
                        .filter(|id| !id.is_empty() && id.len() <= 128)
                    else {
                        return answer(failure(id, -32602, "会话搜索请求 ID 无效"));
                    };
                    self.searches.cancel(request_id);
                    return answer(reply(id, json!({"cancelled":true})));
                }
                "search/list" | "search/create" | "search/update" | "search/delete" => {
                    let Some(path) = &self.app_db else {
                        return answer(failure(id, -32603, "搜索引擎配置库未启用"));
                    };
                    let result = match method {
                        "search/list" => search::list(path),
                        "search/delete" => {
                            search::delete(path, params["id"].as_i64().unwrap_or_default())
                        }
                        _ => search::save(path, params.clone(), method == "search/update"),
                    };
                    return answer(match result {
                        Ok(value) => reply(id, value),
                        Err(error) => failure(id, -32602, &error),
                    });
                }
                "mcp/read" | "mcp/write" => {
                    let response = match &self.mcp {
                        Some(config) => {
                            let result = if method == "mcp/read" {
                                config.read().map(|rows| json!(rows))
                            } else {
                                config.write(&params["servers"])
                            };
                            match result {
                                Ok(result) => reply(id, result),
                                Err(error) => failure(id, -32602, &error),
                            }
                        }
                        None => failure(id, -32602, "此客户端未配置 MCP 服务"),
                    };
                    return answer(response);
                }
                "files/listAttachments" => {
                    let result = self
                        .attachments
                        .as_ref()
                        .ok_or("此客户端未配置附件目录".into())
                        .and_then(|store| {
                            self.require_attachment_session(session)?;
                            let offset = params["offset"]
                                .as_u64()
                                .and_then(|value| usize::try_from(value).ok())
                                .unwrap_or(0);
                            store.list(session, offset, 100)
                        });
                    return answer(match result {
                        Ok(result) => reply(id, result),
                        Err(error) => failure(id, -32602, &error),
                    });
                }
                "files/browse" | "files/preview" | "files/media" | "files/existingOutputs" => {
                    let response = match files::dispatch(
                        &self.data_home,
                        self.app_db.as_deref(),
                        &self.protected_paths,
                        method,
                        params,
                    ) {
                        Ok(result) => reply(id, result),
                        Err(message) => failure(id, -32602, &message),
                    };
                    return answer(response);
                }
                "approval/pending" => {
                    return answer(reply(id, json!({"approvals":self.approvals.pending()})));
                }
                "approval/respond" => {
                    let Some(request) = params["id"].as_str() else {
                        return answer(failure(id, -32602, "缺少审批请求 ID"));
                    };
                    let Some(approved) = params["approved"].as_bool() else {
                        return answer(failure(id, -32602, "缺少审批结果"));
                    };
                    return answer(reply(
                        id,
                        json!({"accepted":self.approvals.respond(request, approved, &params["scope"])}),
                    ));
                }
                "question/pending" => {
                    return answer(reply(id, json!({"questions":self.questions.pending()})));
                }
                "question/respond" => {
                    let Some(request) = params["id"].as_str() else {
                        return answer(failure(id, -32602, "缺少提问请求 ID"));
                    };
                    let Ok(response) = serde_json::from_value::<Answer>(params["answer"].clone())
                    else {
                        return answer(failure(id, -32602, "回答格式无效"));
                    };
                    return answer(reply(
                        id,
                        json!({"accepted":self.questions.respond(request, Some(response))}),
                    ));
                }
                "configuration/pending" if self.desktop_configuration => {
                    return answer(reply(id, json!(self.configuration_cards.pending())));
                }
                "configuration/respond" if self.desktop_configuration => {
                    let result = self.schedules.as_ref().ok_or("定时任务未启用".into()).and_then(
                        |store| app_config::respond(&self.configuration_cards, store, &params,
                            |card| self.active_configuration_turn(card)),
                    );
                    return answer(match result {
                        Ok(text) => reply(id, json!({"text":text})),
                        Err(error) => failure(id, -32602, &error),
                    });
                }
                "schedule/list" | "schedule/save" | "schedule/toggle" | "schedule/delete" => {
                    let result = (|| {
                        let store = self.schedules.as_ref().ok_or("定时任务未启用")?;
                        match method {
                            "schedule/list" => store.list().map(|tasks| json!(tasks)),
                            "schedule/save" => store.save(params.clone()),
                            "schedule/toggle" => {
                                let task = params["id"].as_str().ok_or("缺少任务 ID")?;
                                let enabled = params["enabled"].as_bool().ok_or("缺少启停状态")?;
                                store.toggle(task, enabled).map(|updated| json!(updated))
                            }
                            _ => store
                                .delete(params["id"].as_str().ok_or("缺少任务 ID")?)
                                .map(|deleted| json!(deleted)),
                        }
                    })();
                    return answer(match result {
                        Ok(value) => reply(id, value),
                        Err(error) => failure(id, -32602, &error),
                    });
                }
                "changes/list" => {
                    return queue_result(
                        id,
                        changes::list(&self.data_home, self.app_db.as_deref(), &self.protected_paths, session),
                        None,
                    );
                }
                "changes/undo" => {
                    let _admission = self.admission.lock().unwrap();
                    if self.active.lock().unwrap().contains_key(session) {
                        return answer(failure(id, -32602, "请等待当前轮次结束"));
                    }
                    let change_id = params["changeId"].as_str().unwrap_or_default();
                    return queue_result(
                        id,
                        changes::undo(&self.data_home, self.app_db.as_deref(), &self.protected_paths, session, change_id),
                        None,
                    );
                }
                "turn/start" => return self.start_turn(id, params.clone(), session),
                "turn/interrupt" => {
                    let _admission = self.admission.lock().unwrap();
                    let scope = params["turnId"].as_str().unwrap_or("");
                    let mut active = self.active.lock().unwrap();
                    let interrupted = active
                        .get_mut(session)
                        .filter(|turn| scope.is_empty() || scope == turn.turn_id)
                        .is_some_and(ActiveTurn::stop);
                    let matches_scope = scope.is_empty()
                        || active.get(session).is_some_and(|turn| turn.turn_id == scope);
                    let mut interrupted = interrupted;
                    if matches_scope {
                        self.collaboration.cancel_followups(session);
                        for child in self.collaboration.descendants(session) {
                            interrupted |= active.get_mut(&child).is_some_and(ActiveTurn::stop);
                            self.collaboration.cancel_followups(&child);
                        }
                    }
                    let mut dispatch = answer(reply(id, json!({"interrupted":interrupted})));
                    if interrupted {
                        dispatch.queue_changed = Some(session.into());
                    }
                    return dispatch;
                }
                "session/context" => {
                    let services = self.turn_services();
                    let result = context::status(
                        &self.data_home,
                        self.app_db.as_deref(),
                        session,
                        |config, workdir| {
                            turn::context_tools(
                                &self.data_home,
                                self.app_db.as_deref(),
                                &services,
                                config,
                                workdir,
                                session,
                            )
                        },
                    );
                    return queue_result(id, result, None);
                }
                "session/work" => {
                    let _admission = self.admission.lock().unwrap();
                    let clock = self
                        .active
                        .lock()
                        .unwrap()
                        .get(session)
                        .map(|turn| turn.goal_clock.clone());
                    let result = self.queue_snapshot(session).and_then(|mut snapshot| {
                        if let Some(clock) = clock {
                            snapshot["goal"] = json!(clock.read(&self.data_home, session)?);
                        }
                        Ok(snapshot)
                    });
                    return queue_result(id, result, None);
                }
                "goal/set" | "goal/update" => {
                    let _admission = self.admission.lock().unwrap();
                    let mut active = self.active.lock().unwrap();
                    let turn = active.get_mut(session);
                    let clock = turn
                        .as_ref()
                        .map(|turn| turn.goal_clock.clone())
                        .unwrap_or_default();
                    let running = clock.tracking();
                    let result = if method == "goal/set" {
                        clock.set(&self.data_home, session, params["goal"].clone(), running)
                    } else {
                        serde_json::from_value::<goal::Update>(params["update"].clone())
                            .map_err(|_| TurnError::invalid("目标更新格式无效"))
                            .and_then(|update| {
                                let should_stop = !matches!(update.status.as_str(), "" | "active");
                                let result = clock.update(
                                    &self.data_home,
                                    session,
                                    update,
                                    true,
                                    running,
                                )?;
                                if let Some(turn) = turn
                                    && (should_stop
                                        || result
                                            .as_ref()
                                            .is_some_and(|goal| goal.limit_message().is_some()))
                                {
                                    turn.stop();
                                }
                                Ok(result)
                            })
                    };
                    return queue_result(id, result.map(|goal| json!(goal)), None);
                }
                "session/queueEdit" => {
                    let _admission = self.admission.lock().unwrap();
                    return queue_result(
                        id,
                        queue::edit(&self.data_home, session, params),
                        Some(session),
                    );
                }
                "session/recover" => return self.recover(id, session, params),
                "session/fork" => {
                    let _admission = self.admission.lock().unwrap();
                    if self.active.lock().unwrap().contains_key(session) {
                        return answer(failure(id, -32602, "请先等待当前轮次结束"));
                    }
                    use crate::session::SessionError;
                    return answer(
                        match crate::session::fork(
                            &self.data_home,
                            params,
                            self.attachments.as_ref(),
                        ) {
                            Ok(result) => reply(id, result),
                            Err(SessionError::Invalid(message)) => failure(id, -32602, message),
                            Err(SessionError::InvalidDetail(message)) => {
                                failure(id, -32602, &message)
                            }
                            Err(SessionError::Internal(message)) => failure(id, -32603, &message),
                        },
                    );
                }
                "session/archive" | "session/delete" => {
                    if session.is_empty() {
                        return answer(failure(id, -32602, "需要会话 ID"));
                    }
                    let _admission = self.admission.lock().unwrap();
                    let deleting = method == "session/delete";
                    if !deleting
                        && !params["archived"].is_null()
                        && !params["archived"].is_boolean()
                    {
                        return answer(failure(id, -32602, "归档参数无效"));
                    }
                    let archived = params["archived"].as_bool().unwrap_or(false);
                    let changed = if deleting {
                        crate::session_store::delete(&self.data_home, session, |ids| {
                            self.retire_tree(ids)
                        })
                    } else {
                        crate::session_store::archive_with(
                            &self.data_home,
                            session,
                            archived,
                            |ids| self.retire_tree(ids),
                        )
                    };
                    let ids = match changed {
                        Ok(ids) => ids,
                        Err(error) => return answer(failure(id, -32603, &error.to_string())),
                    };
                    if deleting || archived {
                        self.approvals.forget_write_grants(&ids);
                    }
                    if (deleting || archived)
                        && let Some(browser) = &self.browser
                    {
                        for id in &ids {
                            browser.close(id);
                        }
                    }
                    if deleting {
                        self.code_states
                            .lock()
                            .unwrap()
                            .retain(|(id, _)| !ids.contains(id));
                        if let Some(store) = &self.attachments
                            && let Err(error) = store.revoke_sessions(&ids)
                        {
                            eprintln!("Failed to clean up ownership for deleted sessions: {error}");
                        }
                        return answer(reply(id, json!({"deleted":ids})));
                    }
                    return answer(reply(id, json!({"sessions":ids})));
                }
                "session/resume" => {
                    let turn_id = self
                        .active
                        .lock()
                        .unwrap()
                        .get(session)
                        .filter(|turn| !turn.retired.load(Ordering::Acquire))
                        .map(|turn| turn.turn_id.clone());
                    if let Some(turn_id) = turn_id {
                        if !params["refresh"]["recoveryModel"].is_null() {
                            return answer(failure(
                                id,
                                -32602,
                                "session is already active; configure its model instead",
                            ));
                        }
                        let request =
                            json!({"id":id,"method":method,"params":{"sessionId":session}});
                        let mut response = self.dispatch_base(request.to_string().as_bytes());
                        if let Some(frame) = response
                            .response
                            .as_mut()
                            .filter(|frame| frame["result"].is_object())
                        {
                            frame["result"]["turnId"] = json!(turn_id);
                        }
                        return response;
                    }
                }
                _ => {}
            }
        }
        self.dispatch_base(line)
    }

    fn dispatch_base(&self, line: &[u8]) -> Dispatch {
        let (response, shutdown) = handle_frame(line, &self.data_home, self.app_db.as_deref());
        Dispatch {
            response,
            shutdown,
            pending: None,
            queue_changed: None,
        }
    }

    fn queue_snapshot(&self, session: &str) -> Result<Value, TurnError> {
        if session.is_empty() {
            return Err(TurnError::invalid("需要会话 ID"));
        }
        let active = self.active.lock().unwrap();
        let turn = active.get(session);
        let scheduled: Vec<_> = turn
            .into_iter()
            .flat_map(|turn| {
                turn.steering
                    .iter()
                    .chain(&turn.scheduled)
                    .map(String::as_str)
            })
            .collect();
        queue::snapshot(
            &self.data_home,
            session,
            turn.map(|turn| turn.turn_id.as_str()),
            &scheduled,
        )
    }

    /// Fetch a fresh snapshot only after the caller has written its response.
    pub fn notify_queue(&self, session: &str, notify: &dyn Fn(Value)) {
        let _admission = self.admission.lock().unwrap();
        self.emit_queue(session, notify);
    }

    fn emit_queue(&self, session: &str, notify: &dyn Fn(Value)) {
        if let Ok(params) = self.queue_snapshot(session) {
            notify(json!({"jsonrpc":"2.0","method":"session/queueUpdated","params":params}));
        }
    }

    fn retire_tree(&self, sessions: &[String]) {
        {
            let mut active = self.active.lock().unwrap();
            for session in sessions {
                if let Some(turn) = active.get_mut(session) {
                    turn.retired.store(true, Ordering::Release);
                    turn.stop();
                }
            }
        }
        self.timeline.forget(sessions);
        self.collaboration.retire(sessions);
        self.shells.retire(sessions);
        if let Some(mcp) = &self.mcp {
            for session in sessions {
                mcp.close(Some(session));
            }
        }
    }

    pub(crate) fn spawn_collaborator(
        &self,
        session: &str,
        task: collaboration::Spawn,
        notify: Notify,
    ) -> Result<Value, String> {
        let history_turns = task.history_turns()?;
        let _admission = self.admission.lock().unwrap();
        let budget = self
            .active
            .lock()
            .unwrap()
            .get(session)
            .filter(|active| {
                !active.stopped.load(Ordering::Acquire) && !active.retired.load(Ordering::Acquire)
            })
            .map(|active| active.budget.clone())
            .ok_or("当前轮次已停止")?;
        let node = self.collaboration.reserve(session, &task.task_name)?;
        let prepared = turn::prepare_child(
            &self.data_home,
            self.app_db.as_deref(),
            self.turn_services(),
            &node,
            &self.collaboration.path(session),
            &task,
            history_turns,
        );
        let mut turn = match prepared {
            Ok(turn) => turn,
            Err(error) => {
                self.collaboration
                    .retire(std::slice::from_ref(&node.session));
                return Err(error.message);
            }
        };
        turn.budget = budget;
        self.launch_collaborator(turn, notify);
        Ok(json!({"task_name":node.path,"nickname":task.task_name,"sessionId":node.session}))
    }

    fn launch_collaborator(&self, turn: Box<Turn>, notify: Notify) {
        let pending = self
            .launch(&Value::Null, turn, false)
            .pending
            .expect("child turn admitted");
        let execution: std::pin::Pin<Box<dyn Future<Output = ()> + Send>> =
            Box::pin(pending.run(notify));
        tokio::spawn(execution);
    }

    pub(crate) fn message_collaborator(
        &self,
        session: &str,
        target: &str,
        text: String,
        followup: bool,
        notify: Notify,
    ) -> Result<Value, String> {
        if text.trim().is_empty() || text.len() > 24_000 {
            return Err("子 Agent 消息为空或过长".into());
        }
        let _admission = self.admission.lock().unwrap();
        let node = self.collaboration.target(session, target)?;
        if node.session == session || followup && node.parent.is_empty() {
            return Err("目标不能是当前会话，追加任务仅支持子 Agent".into());
        }
        let active = self.active.lock().unwrap();
        if !active
            .get(session)
            .is_some_and(|turn| !turn.stopped.load(Ordering::Acquire))
        {
            return Err("当前轮次已停止".into());
        }
        let budget = active[session].budget.clone();
        let target_turn = active.get(&node.session);
        // A running agent can consume a follow-up immediately, before its next
        // turn. Do not let that silently bypass either caller's limits.
        if followup && target_turn.is_some_and(|turn| !turn.budget.compatible(&budget)) {
            return Err("子 Agent 正在执行另一轮预算下的任务，待本轮结束后再追加任务".into());
        }
        let running = target_turn.map(|turn| !turn.stopped.load(Ordering::Acquire));
        drop(active);
        let mail = collaboration::Mail {
            from: self.collaboration.path(session),
            text,
            followup,
        };
        if !followup || running == Some(true) {
            self.collaboration.post(&node.session, mail)?;
        } else if running == Some(false) {
            return Err("子 Agent 正在停止，待本轮结束后再追加任务".into());
        } else {
            self.collaboration.check_followup_capacity(&node.session)?;
            let mut turn = turn::prepare_agent_followup(
                &self.data_home,
                self.app_db.as_deref(),
                self.turn_services(),
                &node.session,
                collaboration::Mail::context(&[mail]),
            )
            .map_err(|error| error.message)?;
            turn.budget = budget;
            self.launch_collaborator(turn, notify);
        }
        Ok(json!({"target":node.path,"delivered":true}))
    }

    fn queued_collaborator_turn(
        &self,
        budget: turn::Ledger,
        session: &str,
    ) -> Option<(Box<Turn>, oneshot::Receiver<()>)> {
        if !self.collaboration.has_followup(session)
            || self.collaboration.check_followup_capacity(session).is_err()
        {
            return None;
        }
        let mail = self.collaboration.take_mail(session);
        let context = collaboration::Mail::context(&mail);
        let mut turn = match turn::prepare_agent_followup(
            &self.data_home,
            self.app_db.as_deref(),
            self.turn_services(),
            session,
            context,
        ) {
            Ok(turn) => turn,
            Err(error) => {
                for message in mail {
                    let _ = self.collaboration.post(session, message);
                }
                self.collaboration
                    .complete(session, Some(&error.message), "");
                return None;
            }
        };
        turn.budget = budget;
        let stop = self.reserve(&turn, VecDeque::new());
        Some((turn, stop))
    }

    pub(crate) fn interrupt_collaborator(
        &self,
        session: &str,
        target: &str,
    ) -> Result<Value, String> {
        let _admission = self.admission.lock().unwrap();
        let node = self.collaboration.target(session, target)?;
        if node.parent.is_empty() {
            return Err("只能通过此工具停止子 Agent".into());
        }
        let mut active = self.active.lock().unwrap();
        for id in std::iter::once(node.session.clone())
            .chain(self.collaboration.descendants(&node.session))
        {
            if let Some(turn) = active.get_mut(&id) {
                turn.stop();
            }
            self.collaboration.cancel_followups(&id);
        }
        Ok(collaboration::Hub::previous_status(&node))
    }

    fn reserve(&self, turn: &Turn, scheduled: VecDeque<String>) -> oneshot::Receiver<()> {
        self.collaboration.entered(&turn.session_id);
        let (cancel, stop) = oneshot::channel();
        self.active.lock().unwrap().insert(
            turn.session_id.clone(),
            ActiveTurn {
                budget: turn.budget.clone(),
                turn_id: turn.turn_id.clone(),
                cancel: Some(cancel),
                scheduled,
                steering: None,
                stopped: Arc::new(AtomicBool::new(false)),
                computer_actions: Arc::default(),
                retired: Arc::new(AtomicBool::new(false)),
                goal_clock: Arc::default(),
            },
        );
        stop
    }

    fn launch(&self, id: &Value, turn: Box<Turn>, changed: bool) -> Dispatch {
        let stop = self.reserve(&turn, VecDeque::new());
        let session_id = turn.session_id.clone();
        Dispatch {
            response: Some(reply(id, json!({"turnId":turn.turn_id}))),
            shutdown: false,
            queue_changed: changed.then(|| session_id.clone()),
            pending: Some(PendingTurn {
                turn: Some(turn),
                stop: Some(stop),
                runtime: self.clone(),
                session_id,
                schedule_run: false,
                new_schedule_session: false,
            }),
        }
    }

    fn recover(&self, id: &Value, session: &str, params: &Value) -> Dispatch {
        let _admission = self.admission.lock().unwrap();
        if params["action"] == "dismiss"
            && params["requestId"].as_str().unwrap_or_default().is_empty()
        {
            if self.active.lock().unwrap().contains_key(session) {
                return queue_result(id, Err(TurnError::invalid("请等待当前轮次结束")), None);
            }
            let turn = params["turnId"].as_str().unwrap_or_default();
            return queue_result(
                id,
                queue::review_execution(&self.data_home, session, turn),
                Some(session),
            );
        }
        let request = match queue::request_id(params) {
            Ok(request) => request,
            Err(error) => return queue_result(id, Err(error), None),
        };
        match params["action"].as_str() {
            Some("dismiss") => {
                let mut active = self.active.lock().unwrap();
                let turn = active.get_mut(session);
                let result = queue::dismiss(
                    &self.data_home,
                    session,
                    request,
                    turn.as_ref().map(|turn| turn.turn_id.as_str()),
                );
                if result.is_ok()
                    && let Some(turn) = turn
                {
                    turn.scheduled.retain(|id| id != request);
                    if turn.steering.as_deref() == Some(request) {
                        turn.stop();
                    }
                }
                queue_result(id, result, Some(session))
            }
            Some("resume" | "steer") if !self.active.lock().unwrap().contains_key(session) => {
                match turn::claim(
                    &self.data_home,
                    self.app_db.as_deref(),
                    self.turn_services(),
                    session,
                    request,
                ) {
                    Ok(turn) => self.launch(id, turn, true),
                    Err(error) => queue_result(id, Err(error), None),
                }
            }
            Some("steer") => {
                let turn_id = match queue::queued_turn(&self.data_home, session, request) {
                    Ok(turn_id) => turn_id,
                    Err(error) => return queue_result(id, Err(error), None),
                };
                let mut active = self.active.lock().unwrap();
                let running = active
                    .get_mut(session)
                    .expect("admission holds the active turn");
                if let Some(cancel) = running.cancel.take() {
                    running.stopped.store(true, Ordering::Release);
                    running.scheduled.retain(|id| id != request);
                    running.steering = Some(request.into());
                    let _ = cancel.send(());
                } else if running.steering.as_deref() != Some(request) {
                    return answer(failure(id, -32602, "请等待当前轮次结束"));
                }
                queue_result(
                    id,
                    Ok(json!({"turnId":turn_id,"queued":true})),
                    Some(session),
                )
            }
            Some("resume") => answer(failure(id, -32602, "请等待当前轮次结束")),
            _ => answer(failure(id, -32602, "无效的队列操作")),
        }
    }

    fn start_turn(&self, id: &Value, params: Value, session: &str) -> Dispatch {
        let _admission = self.admission.lock().unwrap();
        let busy = self.active.lock().unwrap().contains_key(session);
        match turn::admit_with_services(
            &self.data_home,
            self.app_db.as_deref(),
            self.turn_services(),
            params,
            busy,
        ) {
            Ok(Admission::Replay { turn_id, queued }) => {
                let mut result = json!({"turnId":turn_id});
                if queued {
                    result["queued"] = json!(true);
                }
                answer(reply(id, result))
            }
            Ok(Admission::Queued {
                turn_id,
                request_id,
            }) => {
                let mut active = self.active.lock().unwrap();
                let running = active
                    .get_mut(session)
                    .expect("admission holds the active turn");
                if running.cancel.is_some() || running.steering.is_some() {
                    running.scheduled.push_back(request_id);
                }
                let mut dispatch = answer(reply(id, json!({"turnId":turn_id,"queued":true})));
                dispatch.queue_changed = Some(session.into());
                dispatch
            }
            Ok(Admission::Start(turn)) => self.launch(id, turn, false),
            Err(error) => answer(failure(id, error.code, &error.message)),
        }
    }
}

impl PendingTurn {
    pub fn created_schedule_session(&self) -> bool {
        self.new_schedule_session
    }

    /// The host can send its RPC acknowledgement before starting the event stream.
    pub async fn run(mut self, notify: Notify) {
        let mut turn = self.turn.take().expect("unstarted turn");
        let mut stop = self.stop.take().expect("unstarted turn cancellation");
        loop {
            let (stopped, retired, goal_clock, computer_actions) = {
                let active = self.runtime.active.lock().unwrap();
                let current = active.get(&self.session_id).expect("active turn");
                (
                    current.stopped.clone(),
                    current.retired.clone(),
                    current.goal_clock.clone(),
                    current.computer_actions.clone(),
                )
            };
            let approval = Arc::new(TurnApproval::new(
                self.runtime.approvals.clone(),
                stopped,
                computer_actions,
                self.session_id.clone(),
                turn.turn_id.clone(),
            ));
            let active = self.runtime.active.clone();
            let relay = notify.clone();
            let timeline = self.runtime.timeline.clone();
            let activity_runtime = self.runtime.clone();
            let answer = self.runtime.collaboration.is_child(&self.session_id)
                .then(|| Arc::new(Mutex::new(String::new())));
            let observed_answer = answer.clone();
            let live_events: Notify = Arc::new(move |event| {
                if event["method"] == "computer/activityChanged" {
                    relay(
                        json!({"jsonrpc":"2.0","method":"computer/status","params":activity_runtime.computer_status()}),
                    );
                    return;
                }
                if event["method"] == "item/completed" && event["params"]["item"]["kind"] == "agentMessage"
                    && let Some(text) = event["params"]["item"]["text"].as_str().filter(|text| !text.is_empty())
                    && let Some(answer) = &observed_answer
                {
                    let limit = text.floor_char_boundary(collaboration::MAX_RESULT_BYTES.min(text.len()));
                    *answer.lock().unwrap() = text[..limit].to_owned();
                }
                timeline.publish(event, &*relay, Some(&retired));
            });
            let mut turn_expired = false;
            let (mut completed, timed_out) = {
                let _ = goal_clock.begin(&self.runtime.data_home, &self.session_id);
                let mut timed_out = false;
                let turn_id = turn.turn_id.clone();
                let code_state = turn.code_mode_enabled().then(|| {
                    let mut states = self.runtime.code_states.lock().unwrap();
                    let existing = states.iter().position(|(id, _)| id == &self.session_id);
                    let entry = existing
                        .and_then(|index| states.remove(index))
                        .unwrap_or_else(|| {
                            (
                                self.session_id.clone(),
                                crate::code_mode::State::new(self.runtime.code_worker.clone()),
                            )
                        });
                    let state = entry.1.clone();
                    states.push_back(entry);
                    if states.len() > 16 {
                        states.pop_front();
                    }
                    state
                });
                let mut time_limit = turn.time_limit();
                let deadline = tokio::time::sleep(time_limit.unwrap_or_default());
                tokio::pin!(deadline);
                let execution = turn.run(
                    stop,
                    live_events.clone(),
                    approval,
                    self.runtime.mcp.as_ref(),
                    Arc::new(move |id| {
                        active
                            .lock()
                            .unwrap()
                            .get(id)
                            .is_some_and(|turn| !turn.retired.load(Ordering::Acquire))
                    }),
                    &self.runtime.questions,
                    &self.runtime,
                    notify.clone(),
                    self.runtime.mobile_attachments.as_ref(),
                    &goal_clock,
                    code_state,
                );
                tokio::pin!(execution);
                loop {
                    tokio::select! {
                        biased;
                        completed = &mut execution => break (completed, timed_out),
                        _ = &mut deadline, if time_limit.is_some() && !turn_expired && !timed_out => {
                            let mut active = self.runtime.active.lock().unwrap();
                            if let Some(turn) = active.get_mut(&self.session_id)
                                && turn.turn_id == turn_id && turn.cancel.is_some() {
                                turn_expired = turn.stop();
                            } else {
                                // Cancellation already requested. Do not poll the elapsed timer again.
                                time_limit = None;
                            }
                        }
                        _ = goal_clock.wait_for_deadline(), if !timed_out && !turn_expired => {
                            timed_out = self.runtime.expire_goal(&self.session_id, &turn_id, &goal_clock, &*live_events);
                        }
                    }
                }
            };
            let runtime = self.runtime.clone();
            let session = self.session_id.clone();
            let notify = notify.clone();
            let schedule_run = std::mem::take(&mut self.schedule_run);
            let next = tokio::task::spawn_blocking(move || {
                let _admission = runtime.admission.lock().unwrap();
                let mut active = runtime
                    .active
                    .lock()
                    .unwrap()
                    .remove(&session)
                    .expect("finishing active turn");
                let interrupted = completed["params"]["error"] == "已中断";
                if interrupted && turn_expired {
                    completed["params"]["error"] = json!("本次时间预算已用尽");
                } else if interrupted && timed_out {
                    completed["params"]["error"] = json!("目标预算已用尽");
                }
                let error = completed["params"]["error"].as_str();
                let successful = error.is_none();
                match active.goal_clock.end(&runtime.data_home, &session, error) {
                    Ok(Some(goal)) if !active.retired.load(Ordering::Acquire) => {
                        notify(json!({"jsonrpc":"2.0","method":"session/workUpdated","params":{"sessionId":session,"goal":goal}}));
                    }
                    Err(error) => eprintln!("Failed to store goal accounting: {}", error.message),
                    _ => {}
                }
                if schedule_run
                    && let Some(store) = &runtime.schedules
                    && let Some(turn_id) = completed["params"]["turnId"].as_str()
                {
                    match store.complete(&session, turn_id, completed["params"]["error"].as_str()) {
                        Ok(Some(result)) => {
                            runtime.emit_schedules(&*notify);
                            notify(json!({"jsonrpc":"2.0","method":"schedule/completed","params":result}));
                        }
                        Err(error) => eprintln!("Failed to store scheduled turn completion: {error}"),
                        Ok(None) => {}
                    }
                }
                if active.retired.load(Ordering::Acquire) {
                    return None;
                }
                if let Some(answer) = answer {
                    runtime.collaboration.complete(&session, error, &answer.lock().unwrap());
                }
                runtime.timeline.publish(completed, &*notify, None);
                let had_scheduled = !active.scheduled.is_empty() || active.steering.is_some();
                let candidate = if runtime.external_text {
                    None
                } else {
                    match active.steering.take() {
                        Some(request) if successful || interrupted => Some(request),
                        None if successful => active.scheduled.pop_front(),
                        _ => None,
                    }
                };
                let next = candidate.and_then(|request| {
                    let turn = turn::claim(
                        &runtime.data_home,
                        runtime.app_db.as_deref(),
                        runtime.turn_services(),
                        &session,
                        &request,
                    )
                    .ok()?;
                    let stop = runtime.reserve(&turn, std::mem::take(&mut active.scheduled));
                    Some((turn, stop))
                });
                let next = next.or_else(|| {
                    if successful && !active.stopped.load(Ordering::Acquire) {
                        runtime.queued_collaborator_turn(active.budget.clone(), &session)
                    } else {
                        runtime.collaboration.cancel_followups(&session);
                        None
                    }
                });
                if had_scheduled || !successful {
                    runtime.emit_queue(&session, &*notify);
                }
                next
            })
            .await
            .expect("advance queue task");
            let Some(next) = next else {
                break;
            };
            (turn, stop) = next;
        }
    }
}

impl Drop for PendingTurn {
    fn drop(&mut self) {
        if let Some(turn) = self.turn.take() {
            // Transport disappeared between durable admission and acknowledgement.
            // Retain the user's text and expose the unfinished submission for recovery.
            let _admission = self.runtime.admission.lock().unwrap();
            if self.schedule_run
                && let Some(store) = &self.runtime.schedules
            {
                let _ = store.complete(&self.session_id, &turn.turn_id, Some("任务未启动"));
            }
            turn.abandon();
            self.runtime.active.lock().unwrap().remove(&self.session_id);
        }
    }
}

fn answer(response: Value) -> Dispatch {
    Dispatch {
        response: Some(response),
        shutdown: false,
        pending: None,
        queue_changed: None,
    }
}

fn local_result(dispatch: &Dispatch) -> Result<&Value, String> {
    let response = dispatch.response.as_ref().ok_or("未收到内核响应")?;
    if let Some(message) = response["error"]["message"].as_str() {
        return Err(message.into());
    }
    response
        .get("result")
        .ok_or_else(|| "未收到内核结果".into())
}

fn queue_result(id: &Value, result: Result<Value, TurnError>, changed: Option<&str>) -> Dispatch {
    match result {
        Ok(result) => {
            let mut dispatch = answer(reply(id, result));
            dispatch.queue_changed = changed.map(str::to_owned);
            dispatch
        }
        Err(error) => answer(failure(id, error.code, &error.message)),
    }
}

fn reply(id: &Value, result: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":result})
}

fn failure(id: &Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}
