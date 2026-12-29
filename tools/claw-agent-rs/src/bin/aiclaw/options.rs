use std::{
    env,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Default, PartialEq)]
pub enum Mode {
    #[default]
    Chat,
    Exec,
    Resume,
    Sessions,
    Providers,
    Models,
    Config,
}

#[derive(Default)]
pub struct Options {
    pub budget: serde_json::Map<String, serde_json::Value>,
    pub run: aiclaw_app_server::runtime::RunOptions,
    pub mode: Mode,
    pub resume: bool,
    pub last: bool,
    pub json: bool,
    pub open: bool,
    pub help: bool,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub home: PathBuf,
    pub app_db: Option<PathBuf>,
    pub config: PathBuf,
    pub provider: i64,
    pub model: String,
    pub base_url: String,
    pub provider_type: String,
    pub api_protocol: String,
    pub models: String,
    cwd_set: bool,
    app_db_set: bool,
}

impl Options {
    pub fn parse(arguments: &[String]) -> Result<Self, String> {
        let mut options = Self {
            provider_type: "openai-compatible".into(),
            ..Self::default()
        };
        let mut args = arguments.iter().map(String::as_str).peekable();
        if let Some(mode) = match args.peek().copied() {
            Some("exec") => Some(Mode::Exec),
            Some("resume") => Some(Mode::Resume),
            Some("sessions") => Some(Mode::Sessions),
            Some("providers") => Some(Mode::Providers),
            Some("models") => Some(Mode::Models),
            Some("config") => Some(Mode::Config),
            _ => None,
        } {
            options.mode = mode;
            args.next();
        }
        options.resume = options.mode == Mode::Resume;
        if options.mode == Mode::Exec && args.peek() == Some(&"resume") {
            options.resume = true;
            args.next();
        }
        while let Some(arg) = args.next() {
            match arg {
                "--" => {
                    options.args.extend(args.map(str::to_owned));
                    break;
                }
                "-h" | "--help" => {
                    options.help = true;
                    return Ok(options);
                }
                "-" => {
                    options.args.push(arg.into());
                    continue;
                }
                _ if !arg.starts_with('-') => {
                    options.args.push(arg.into());
                    continue;
                }
                _ => {}
            }
            let arg = arg.trim_start_matches('-');
            let (key, inline) = arg
                .split_once('=')
                .map_or((arg, None), |(key, value)| (key, Some(value)));
            let mut value = || {
                inline
                    .or_else(|| args.next())
                    .ok_or_else(|| format!("--{key} requires a value"))
            };
            let flag = || match inline {
                None | Some("true" | "1") => Ok(true),
                Some("false" | "0") => Ok(false),
                Some(_) => Err(format!("--{key} needs true or false")),
            };
            let mut choice = |allowed: &[&str]| -> Result<String, String> {
                let selected = value()?;
                if !allowed.contains(&selected) {
                    return Err(format!("--{key} expects {}", allowed.join("|")));
                }
                Ok(selected.into())
            };
            match key {
                "max-tokens" | "max-seconds" => {
                    let n = value()?.parse::<u64>().ok().filter(|n| *n > 0)
                        .ok_or_else(|| format!("--{key} needs a positive integer"))?;
                    if key == "max-seconds" && n > 31_536_000 {
                        return Err("--max-seconds cannot exceed one year".into());
                    }
                    let field = if key == "max-tokens" { "tokens" } else { "seconds" };
                    options.budget.insert(field.to_owned(), n.into());
                }
                "max-cost-usd" | "usd-per-million" => {
                    let n = value()?.parse::<f64>().ok().filter(|n| n.is_finite() && *n > 0.0)
                        .ok_or_else(|| format!("--{key} needs a positive number"))?;
                    let field = if key == "max-cost-usd" { "costUsd" } else { "usdPerMillion" };
                    options.budget.insert(field.to_owned(), n.into());
                }
                "effort" => {
                    options.run.effort = Some(choice(&[
                        "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
                    ])?)
                }
                "verbosity" => options.run.verbosity = Some(choice(&["low", "medium", "high"])?),
                "reasoning-summary" => {
                    options.run.summary = Some(choice(&["none", "auto", "concise", "detailed"])?)
                }
                "service-tier" => {
                    options.run.service_tier =
                        Some(choice(&["auto", "default", "flex", "priority", "scale"])?)
                }
                "web-search" => options.run.web_search = Some(choice(&["on", "off"])? == "on"),
                "memory-reads" => options.run.memory_reads = Some(choice(&["on", "off"])? == "on"),
                "approval" | "approval-policy" => {
                    options.run.approval =
                        Some(choice(&["always", "on-write", "auto", "never", "bypass"])?)
                }
                "json" => options.json = flag()?,
                "last" => options.last = flag()?,
                "open" if options.mode == Mode::Sessions => options.open = flag()?,
                "cwd" => {
                    options.cwd = value()?.into();
                    options.cwd_set = true;
                }
                "data-home" => options.home = value()?.into(),
                "app-db" => {
                    options.app_db = Some(value()?.into());
                    options.app_db_set = true;
                }
                "config" => options.config = value()?.into(),
                "model" => options.model = value()?.into(),
                "provider" => {
                    options.provider = value()?.parse::<i64>().map_err(|_| "invalid provider ID")?
                }
                "base-url" if options.mode == Mode::Providers => options.base_url = value()?.into(),
                "type" if options.mode == Mode::Providers => {
                    options.provider_type = value()?.into()
                }
                "api-protocol" if options.mode == Mode::Providers => {
                    options.api_protocol = value()?.into()
                }
                "models" if options.mode == Mode::Providers => options.models = value()?.into(),
                _ => return Err(format!("unknown option: --{key}")),
            }
        }
        if options.json && options.mode != Mode::Exec {
            return Err("--json requires exec".into());
        }
        if options.last && !options.resume {
            return Err("--last requires resume".into());
        }
        if options.provider < 0 {
            return Err("--provider must be a positive ID".into());
        }
        if options.resume {
            let min = usize::from(!options.last);
            match options.mode {
                Mode::Resume if options.args.len() != min => {
                    return Err("use aiclaw resume SESSION_ID or aiclaw resume --last".into());
                }
                Mode::Exec if options.args.len() <= min => return Err(
                    "use aiclaw exec resume SESSION_ID PROMPT or aiclaw exec resume --last PROMPT"
                        .into(),
                ),
                _ => {}
            }
            if !options.last && options.cwd_set {
                return Err("an explicit session ID uses its saved directory".into());
            }
            if options.provider != 0 || !options.model.is_empty() {
                return Err("resume uses the session's saved model".into());
            }
        }
        if options.budget.contains_key("costUsd") != options.budget.contains_key("usdPerMillion") {
            return Err("use --max-cost-usd and --usd-per-million together".into());
        }
        Ok(options)
    }

    pub fn paths(&mut self) -> Result<Vec<PathBuf>, String> {
        let user_home = env::home_dir().ok_or("cannot resolve the home directory")?;
        let app_dir = user_home.join(".aiclaw");
        if self.home.as_os_str().is_empty() {
            self.home = app_dir.join("cli");
        }
        self.home = absolute(&self.home)?;
        private_dir(&self.home).map_err(|error| error.to_string())?;
        self.home = std::fs::canonicalize(&self.home).map_err(|error| error.to_string())?;
        if [app_dir.join("agent-home"), user_home.join(".claw-agent")]
            .iter()
            .any(|path| {
                path == &self.home
                    || std::fs::canonicalize(path).is_ok_and(|path| path == self.home)
            })
        {
            return Err(
                "choose a CLI session directory separate from the desktop session store".into(),
            );
        }
        self.app_db = match self.app_db.take() {
            Some(path) if !path.as_os_str().is_empty() => Some(absolute(&path)?),
            _ if !self.app_db_set => Some(self.home.join("aiclaw.db")),
            _ => None,
        };
        self.config = if self.config.as_os_str().is_empty() {
            self.home.join("config.json")
        } else {
            absolute(&self.config)?
        };
        if !self.resume || self.last {
            let cwd = absolute(&self.cwd)?;
            self.cwd = std::fs::canonicalize(cwd).map_err(|error| format!("workspace: {error}"))?;
            if !self.cwd.is_dir() {
                return Err("workspace is not a directory".into());
            }
        }
        Ok(vec![app_dir, self.config.clone()])
    }
}

fn absolute(path: &Path) -> Result<PathBuf, String> {
    std::path::absolute(path)
        .map_err(|error| error.to_string())
        .or_else(|error| {
            if path.as_os_str().is_empty() {
                env::current_dir().map_err(|error| error.to_string())
            } else {
                Err(error)
            }
        })
}

pub fn private_dir(path: &Path) -> std::io::Result<()> {
    let mut directory = std::fs::DirBuilder::new();
    directory.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        directory.mode(0o700);
    }
    directory.create(path)
}
