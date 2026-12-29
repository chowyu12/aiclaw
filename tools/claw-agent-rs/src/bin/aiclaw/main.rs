use std::{collections::HashSet, env, path::Path, process::ExitCode, sync::Arc, time::Duration};

use aiclaw_app_server::runtime::{Dispatch, Runtime};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use uuid::Uuid;

mod options;
mod sessions;
mod settings;
mod terminal;

use options::{Mode, Options};
use sessions::field;
use terminal::{Console, Input, safe};

const USAGE: &str = "AIClaw terminal agent

Usage:
  aiclaw [--cwd DIR] [PROMPT]
  aiclaw exec [--json] [--cwd DIR] PROMPT
  aiclaw exec --json -                  Read the prompt from stdin
  aiclaw exec resume SESSION_ID [--json] PROMPT
  aiclaw exec resume --last [--cwd DIR] [--json] PROMPT
  aiclaw resume SESSION_ID | --last
  aiclaw sessions list | search QUERY [--open] | open ID_OR_LINK | show ID
  aiclaw config show
  aiclaw providers list | add NAME --base-url URL --models MODEL[,MODEL...]
  aiclaw models list | use --provider ID --model MODEL
  aiclaw --version

Options: --model ID · --provider ID · --data-home DIR · --app-db FILE · --config FILE
Chat, exec and resume overrides:
  --max-tokens N · --max-seconds N · --max-cost-usd USD --usd-per-million RATE (per message, blended estimate)
  --effort none|minimal|low|medium|high|xhigh|max|ultra · --verbosity low|medium|high
  --reasoning-summary none|auto|concise|detailed (Responses) · --service-tier auto|default|flex|priority|scale
  --web-search on|off (requires configured search) · --memory-reads on|off
  --approval always|on-write|auto|never|bypass (default always, bypass skips approval)
Interactive commands: /open ID_OR_LINK, /exit, /quit. Ctrl+C interrupts the active turn.
Standalone model selection: AICLAW_BASE_URL, AICLAW_MODEL and AICLAW_LLM_KEY.
";

const INTERRUPTED: &str = "interrupted";
const REQUIRED_INPUT: &str =
    "operation requires interactive approval or input; run aiclaw in a terminal";
const VERSION: &str = match option_env!("AICLAW_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};

struct Failure {
    message: String,
    code: Option<String>,
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self {
            message,
            code: None,
        }
    }
}

impl From<&str> for Failure {
    fn from(message: &str) -> Self {
        message.to_owned().into()
    }
}

struct Shutdown<'a>(&'a Runtime);

impl Drop for Shutdown<'_> {
    fn drop(&mut self) {
        self.0.interrupt_all();
    }
}

fn main() -> ExitCode {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    if let Some(result) = aiclaw_app_server::code_mode_worker_command() {
        return if result.is_ok() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
    }
    cli_main()
}

#[tokio::main]
async fn cli_main() -> ExitCode {
    let args = match env::args_os()
        .skip(1)
        .map(|arg| arg.into_string())
        .collect::<Result<Vec<_>, _>>()
    {
        Ok(args) => args,
        Err(_) => {
            eprintln!("CLI arguments must be UTF-8");
            return ExitCode::FAILURE;
        }
    };
    if matches!(args.as_slice(), [arg] if matches!(arg.as_str(), "--version" | "-v" | "version")) {
        println!("{VERSION}");
        return ExitCode::SUCCESS;
    }
    let mut options = match Options::parse(&args) {
        Ok(options) => options,
        Err(error) => {
            eprintln!("{}", safe(&error));
            return ExitCode::FAILURE;
        }
    };
    if options.help {
        print!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    let console = Console::new();
    let input = Input::new();
    let result = run(&mut options, &console, &input).await;
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let output = async {
                if options.json {
                    let mut event = json!({"type":"error","error":error.message});
                    if let Some(code) = &error.code {
                        event["error_code"] = json!(code);
                    }
                    console.event(event).await
                } else {
                    console
                        .write(true, format!("{}\n", safe(&error.message)))
                        .await
                }
            };
            let _ = tokio::time::timeout(Duration::from_secs(1), output).await;
            if error.message == INTERRUPTED {
                ExitCode::from(130)
            } else {
                ExitCode::FAILURE
            }
        }
    }
}

async fn run(options: &mut Options, out: &Console, input: &Input) -> Result<(), Failure> {
    let mut prompt_args = options.args.as_slice();
    let explicit = if options.resume && !options.last {
        let (target, rest) = prompt_args.split_first().ok_or("missing session ID")?;
        prompt_args = rest;
        Some(sessions::id(target)?.to_owned())
    } else {
        None
    };
    let mut prompt = prompt_args.join(" ");
    if options.mode == Mode::Exec {
        if prompt == "-" {
            prompt = tokio::select! {
                biased;
                _ = tokio::signal::ctrl_c() => return Err(INTERRUPTED.into()),
                result = input.read(true) => result?.unwrap_or_default()
            };
        }
        if prompt.trim().is_empty() {
            return Err("exec requires a prompt; use - to read stdin".into());
        }
    }
    let protected = options.paths()?;
    let _lock = lock(&options.home)?;
    let mut runtime = Runtime::new(options.home.clone(), options.app_db.clone())
        .with_protected_paths(protected)
        .with_run_options(options.run.clone())
        .with_cli_mcp_config(options.config.clone())
        .with_user_input();
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        let executable = env::current_exe()
            .map_err(|error| format!("cannot resolve the Code Mode worker executable: {error}"))?;
        runtime = runtime.with_code_worker(executable);
    }
    if let Some(home) = env::home_dir() {
        runtime = runtime.with_skills(home, options.home.clone());
    }
    runtime.set_desktop_policy(options.run.approval.as_deref().unwrap_or("always"))?;
    let _shutdown = Shutdown(&runtime);
    match options.mode {
        Mode::Sessions => {
            return tokio::select! {
                _ = tokio::signal::ctrl_c() => Err(INTERRUPTED.into()),
                result = sessions::run(&runtime, options, out, input) => result.map_err(Failure::from),
            };
        }
        Mode::Providers | Mode::Models | Mode::Config => {
            return settings::run(&runtime, options, out)
                .await
                .map_err(Failure::from);
        }
        _ => {}
    }
    let config = settings::config(&options.config)?;
    let state = if options.resume {
        let session = match explicit {
            Some(id) => id,
            None => sessions::latest(&runtime, &options.cwd)?,
        };
        call(&runtime, "session/resume", json!({"sessionId":session}))?
    } else {
        let model = settings::choose_model(&runtime, options, &config)?;
        call(
            &runtime,
            "session/start",
            json!({"model":model,"workdir":options.cwd,"approvalPolicy":"always"}),
        )?
    };
    let session = field(&state, "sessionId");
    if options.mode == Mode::Exec {
        if options.json {
            out.event(
                json!({"type":"session.started","session_id":session,"model":state["model"]}),
            )
            .await?;
        }
        return run_turn(&runtime, session, &prompt, &options.budget, options.json, out, None).await;
    }
    out.write(
        true,
        format!(
            "AIClaw · {} · {}\nSession {session}\n",
            safe(field(&state, "model")),
            safe(field(&state, "workspace"))
        ),
    )
    .await?;
    if options.resume {
        sessions::transcript(&runtime, session, false, out).await?;
    }
    loop {
        if !prompt.trim().is_empty() {
            if let Err(error) = run_turn(&runtime, session, &prompt, &options.budget, false, out, Some(input)).await
            {
                out.write(true, format!("{}\n", safe(&error.message)))
                    .await?;
            }
        }
        out.write(true, "\n> ").await?;
        let line = tokio::select! {
            biased;
            _ = tokio::signal::ctrl_c() => return Err(INTERRUPTED.into()),
            result = input.read(false) => result?,
        };
        let Some(line) = line else {
            return Ok(());
        };
        prompt = line;
        match prompt.trim() {
            "/exit" | "/quit" => return Ok(()),
            command if command.starts_with("/open ") => {
                if let Err(error) =
                    sessions::transcript(&runtime, command[6..].trim(), true, out).await
                {
                    out.write(true, format!("{}\n", safe(&error))).await?;
                }
                prompt.clear();
            }
            _ => {}
        }
    }
}

fn lock(home: &Path) -> Result<rusqlite::Connection, String> {
    let connection = rusqlite::Connection::open(home.join("cli-lock.db"))
        .map_err(|error| format!("open CLI session directory: {error}"))?;
    connection
        .busy_timeout(Duration::ZERO)
        .map_err(|error| error.to_string())?;
    connection
        .execute_batch("BEGIN IMMEDIATE")
        .map_err(|error| {
            format!("cannot lock CLI session directory (another CLI may be using it): {error}")
        })?;
    Ok(connection)
}

fn dispatch(runtime: &Runtime, method: &str, params: Value) -> Dispatch {
    runtime.dispatch(
        json!({"jsonrpc":"2.0","id":1,"method":method,"params":params})
            .to_string()
            .as_bytes(),
    )
}

fn response(dispatch: &mut Dispatch) -> Result<Value, String> {
    let result = dispatch.response.take().ok_or("no response from AIClaw")?;
    if let Some(error) = result["error"]["message"].as_str() {
        return Err(error.into());
    }
    Ok(result["result"].clone())
}

pub fn call(runtime: &Runtime, method: &str, params: Value) -> Result<Value, String> {
    response(&mut dispatch(runtime, method, params))
}

async fn run_turn(
    runtime: &Runtime,
    session: &str,
    prompt: &str,
    budget: &serde_json::Map<String, Value>,
    json: bool,
    out: &Console,
    input: Option<&Input>,
) -> Result<(), Failure> {
    // Install one listener before the turn can send its first model request.
    #[cfg(unix)]
    let signal = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt());
    #[cfg(windows)]
    let signal = tokio::signal::windows::ctrl_c();
    let mut signal = signal.map_err(|error| format!("cannot listen for Ctrl+C: {error}"))?;
    let interrupt = signal.recv();
    tokio::pin!(interrupt);

    let now = jiff::Zoned::now();
    let mut request = dispatch(
        runtime,
        "turn/start",
        json!({"sessionId":session,"text":prompt,"budget":budget,
        "requestId":Uuid::new_v4().to_string(),"timeZone":now.time_zone().iana_name(),
        "utcOffsetMinutes":now.offset().seconds()/60,"idleOnly":true}),
    );
    let reply = response(&mut request)?;
    let turn = field(&reply, "turnId");
    let pending = request.pending.take().ok_or("turn did not start")?;
    let (send, mut events) = mpsc::unbounded_channel();
    let worker = tokio::spawn(pending.run(Arc::new(move |event| {
        let _ = send.send(event);
    })));
    let mut render = Renderer {
        out,
        session,
        turn,
        json,
        agent: HashSet::new(),
        streamed: HashSet::new(),
    };
    let stopped = loop {
        let frame = tokio::select! {
            biased;
            _ = &mut interrupt => break Err(INTERRUPTED.to_owned()),
            event = events.recv() => event,
        };
        let Some(frame) = frame else {
            break Err("AIClaw closed the turn unexpectedly".into());
        };
        let params = &frame["params"];
        if params["sessionId"] != session || params["turnId"] != turn {
            continue;
        }
        if frame["method"] == "turn/completed" {
            let error = params["error"].as_str().map(|message| Failure {
                message: message.into(),
                code: params["errorCode"].as_str().map(str::to_owned),
            });
            let written = tokio::select! {
                biased;
                _ = &mut interrupt => Err(INTERRUPTED.into()),
                result = render.completed(params) => result,
            };
            if let Err(error) = written {
                break Err(error);
            }
            let _ = worker.await;
            return error.map_or(Ok(()), Err);
        }
        let outcome = tokio::select! {
            biased;
            _ = &mut interrupt => Err(INTERRUPTED.into()),
            result = handle_frame(runtime, &frame, input, &mut render) => result,
        };
        if let Err(error) = outcome {
            break Err(error);
        }
    };
    let _ = call(
        runtime,
        "turn/interrupt",
        json!({"sessionId":session,"turnId":turn}),
    );
    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(frame) = events.recv().await {
            if frame["method"] == "turn/completed"
                && frame["params"]["turnId"] == turn
                && frame["params"]["sessionId"] == session
            {
                let _ = tokio::time::timeout(
                    Duration::from_millis(500),
                    render.completed(&frame["params"]),
                )
                .await;
                break;
            }
        }
        let _ = worker.await;
    })
    .await;
    stopped.map_err(Failure::from)
}

async fn handle_frame(
    runtime: &Runtime,
    frame: &Value,
    input: Option<&Input>,
    render: &mut Renderer<'_>,
) -> Result<(), String> {
    let params = &frame["params"];
    let method = field(frame, "method");
    if matches!(method, "approval/request" | "userInput/request") {
        let input = input.ok_or(REQUIRED_INPUT)?;
        let id = &frame["id"];
        if method == "approval/request" {
            let title = safe(field(params, "title"));
            let detail = safe(field(params, "detail"));
            render
                .out
                .write(true, format!("\n{title}\n{detail}\nAllow once? [y/N] "))
                .await?;
            let answer = input.read(false).await?.unwrap_or_default();
            let approve = matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes");
            call(
                runtime,
                "approval/respond",
                json!({"id":id,"approved":approve}),
            )?;
        } else {
            let question = safe(field(params, "question"));
            render.out.write(true, format!("\n{question}\n")).await?;
            for option in params["options"].as_array().into_iter().flatten() {
                render
                    .out
                    .write(
                        true,
                        format!(
                            "- {} {}\n",
                            safe(field(option, "label")),
                            safe(field(option, "description"))
                        ),
                    )
                    .await?;
            }
            render.out.write(true, "Answer (blank to skip): ").await?;
            let answer = input.read(false).await?.unwrap_or_default();
            call(
                runtime,
                "question/respond",
                json!({"id":id,"answer":{"text":answer.trim(),"skipped":answer.trim().is_empty()}}),
            )?;
        }
        Ok(())
    } else {
        render.event(method, params).await
    }
}

struct Renderer<'a> {
    out: &'a Console,
    session: &'a str,
    turn: &'a str,
    json: bool,
    agent: HashSet<String>,
    streamed: HashSet<String>,
}

impl Renderer<'_> {
    async fn event(&mut self, method: &str, params: &Value) -> Result<(), String> {
        let item = &params["item"];
        let kind = field(item, "kind");
        let id = field(item, "id");
        let text = field(item, "text");
        let mut event = json!({"session_id":self.session,"turn_id":self.turn});
        match (method, kind) {
            ("turn/started", _) => event["type"] = json!("turn.started"),
            ("item/started", "agentMessage") => {
                self.agent.insert(id.into());
                return Ok(());
            }
            ("item/delta", _) if self.agent.contains(field(params, "itemId")) => {
                let id = field(params, "itemId");
                let delta = field(params, "delta");
                if !self.json {
                    self.streamed.insert(id.into());
                    return self.out.write(false, safe(delta)).await;
                }
                event["type"] = json!("message.delta");
                event["item_id"] = json!(id);
                event["delta"] = json!(delta);
            }
            ("item/completed", "agentMessage") => {
                self.agent.remove(id);
                let streamed = self.streamed.remove(id);
                if !self.json {
                    let output = if streamed {
                        "\n".into()
                    } else {
                        format!("{}\n", safe(text))
                    };
                    return self.out.write(false, output).await;
                }
                event["type"] = json!("message.completed");
                event["item_id"] = json!(id);
                event["text"] = json!(text);
            }
            ("item/progress", _) => {
                if !self.json {
                    return self
                        .out
                        .write(true, format!("MCP {}\n", safe(field(params, "message"))))
                        .await;
                }
                event["type"] = json!("tool.progress");
                event["item_id"] = params["itemId"].clone();
                event["message"] = params["message"].clone();
            }
            ("item/completed" | "item/started", "toolCall") => {
                event["type"] = json!(if method == "item/started" {
                    "tool.started"
                } else {
                    "tool.completed"
                });
                event["item_id"] = json!(id);
                event["tool"] = item["toolName"].clone();
                if item["toolFailed"] == true {
                    event["failed"] = json!(true);
                }
            }
            ("item/completed", "notice") => {
                return self.out.write(true, format!("{}\n", safe(text))).await;
            }
            ("session/toolsUpdated", _) => {
                if let Some(status) = params["mcpStatus"].as_object() {
                    for (name, detail) in status {
                        let detail = detail.as_str().unwrap_or_default();
                        if detail.contains("失败") || detail.contains("超时") {
                            self.out
                                .write(true, format!("MCP {}: {}\n", safe(name), safe(detail)))
                                .await?;
                        }
                    }
                }
                return Ok(());
            }
            _ => return Ok(()),
        }
        if self.json {
            self.out.event(event).await
        } else {
            Ok(())
        }
    }

    async fn completed(&self, params: &Value) -> Result<(), String> {
        if !self.json {
            return Ok(());
        }
        let mut event =
            json!({"type":"turn.completed","session_id":self.session,"turn_id":self.turn});
        for (source, target) in [
            ("usage", "usage"),
            ("error", "error"),
            ("errorCode", "error_code"),
        ] {
            if !params[source].is_null() {
                event[target] = params[source].clone();
            }
        }
        self.out.event(event).await
    }
}
