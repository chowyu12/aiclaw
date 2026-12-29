use std::{path::Path, process::Stdio, sync::Mutex, time::Duration};

use aho_corasick::{AhoCorasick, MatchKind};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    process::{Child, Command},
    sync::oneshot,
    time,
};

const MAX_TIMEOUT_SECONDS: u64 = 1800;

use crate::{
    command_process::{kill_tree, model_shell, stream},
    command_sandbox::Sandbox,
};

#[derive(Deserialize)]
pub(crate) struct Input {
    pub command: String,
    pub cwd: Option<String>,
    pub reason: Option<String>,
    timeout_seconds: Option<u64>,
    session: Option<String>,
}

pub(crate) struct Output {
    pub text: String,
    pub complete: bool,
    pub timed_out: bool,
    pub exit_code: Option<i32>,
}

pub(crate) struct Redactor {
    secrets: Vec<String>,
    matcher: Option<AhoCorasick>,
}

impl Redactor {
    pub(crate) fn new(credential: Option<&str>) -> Result<Self, String> {
        static SECRET: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(r"(?i)(^|[-_])(token|password|passwd|secret|api[-_]?key|key|credentials?|authorization|cookie|private[-_]?key)([-_]|$)")
                .expect("valid credential name pattern")
        });
        let mut secrets = credential
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        secrets.extend(std::env::vars_os().filter_map(|(key, value)| {
            SECRET
                .is_match(&key.to_string_lossy())
                .then(|| value.to_string_lossy().into_owned())
        }));
        Self::from_secrets(secrets)
    }

    fn from_secrets(mut secrets: Vec<String>) -> Result<Self, String> {
        secrets.retain(|secret| !secret.is_empty());
        secrets.sort_unstable();
        secrets.dedup();
        let matcher = (!secrets.is_empty())
            .then(|| {
                AhoCorasick::builder()
                    .match_kind(MatchKind::LeftmostLongest)
                    .build(&secrets)
            })
            .transpose()
            .map_err(|_| "无法初始化命令输出的凭据过滤")?;
        Ok(Self { secrets, matcher })
    }

    pub(crate) fn text(&self, mut text: String, complete: bool) -> String {
        let Some(matcher) = &self.matcher else {
            return text;
        };
        if !complete {
            let bytes = text.as_bytes();
            let longest = self
                .secrets
                .iter()
                .filter_map(|value| {
                    let value = value.as_bytes();
                    let limit = bytes.len().min(value.len());
                    (1..=limit)
                        .rev()
                        .find(|&size| bytes.ends_with(&value[..size]))
                })
                .max()
                .unwrap_or(0);
            if longest != 0 {
                text.truncate(text.floor_char_boundary(text.len() - longest));
                text.push_str("[REDACTED]");
            }
        }
        let mut result = String::new();
        matcher.replace_all_with(&text, &mut result, |_, _, output| {
            output.push_str("[REDACTED]");
            true
        });
        result
    }
}

pub(crate) fn definition() -> Value {
    let mut definition = json!({
        "name": "run_command",
        "description": "Run a shell command on the desktop and return its output. Each call starts a fresh non-interactive shell.",
        "parameters": {
            "type": "object",
            "properties": {
                "command": {"type": "string", "description": "Full command line"},
                "cwd": {"type": "string", "description": "Working directory. Defaults to the session workspace or the user's home directory"},
                "timeout_seconds": {"type": "integer", "minimum": 1, "maximum": MAX_TIMEOUT_SECONDS, "description": "Wait up to this many seconds for completion. Defaults to 60. Set it to suit the task; the user can stop while it runs."},
                "reason": {"type": "string", "description": "Explain why this command is needed to the user"}
            },
            "required": ["command"],
            "additionalProperties": false
        }
    });
    if crate::shell_sessions::SUPPORTED {
        definition["description"] = json!(
            r#"Run a shell command on the desktop. Pass session="new" to keep its shell state, or reuse the returned shell ID."#
        );
        definition["parameters"]["properties"]["session"] = json!({
            "type": "string",
            "description": "Use new to start a persistent shell in cwd. Reuse the returned shell ID to keep its directory and environment, leaving cwd unset."
        });
    }
    definition
}

impl Input {
    pub(crate) fn parse(arguments: &str) -> Result<Self, String> {
        let input: Self = serde_json::from_str(arguments).map_err(|_| "无效的命令参数")?;
        if input.command.trim().is_empty()
            || input.command.len() > 100_000
            || input.command.contains('\0')
        {
            return Err("命令为空、过长或含无效字符".into());
        }
        if input.shell_session().is_some() && !crate::shell_sessions::SUPPORTED {
            return Err("当前系统仅支持单次命令".into());
        }
        // Match the legacy deny list before any approval or process creation.
        const DENIED: &[&str] = &[
            "rm -rf /",
            "rm -rf ~",
            "rm -rf $home",
            "mkfs",
            "dd if=",
            ":(){:|:&};:",
            "> /dev/sda",
            "chmod -r 777 /",
            "chown -r",
            "shutdown",
            "reboot",
            "halt",
            "poweroff",
            "init 0",
            "init 6",
            "kill -9 1",
            "useradd",
            "userdel",
            "usermod",
            "passwd",
            "visudo",
            "iptables -f",
            "iptables -x",
            "nft flush",
            "crontab -r",
            "systemctl disable",
            "> /etc/",
            "tee /etc/",
            "mount ",
            "umount ",
            "fdisk ",
            "parted ",
            "wipefs",
            "diskutil erase",
            "format c:",
            r"del /f /s /q c:\",
            r"rd /s /q c:\",
            r"remove-item -recurse -force c:\",
        ];
        let normalized = input
            .command
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase();
        if let Some(pattern) = DENIED.iter().find(|pattern| normalized.contains(**pattern)) {
            return Err(format!("命令包含被禁止的操作（{}）", pattern.trim()));
        }
        Ok(input)
    }

    pub(crate) fn shell_session(&self) -> Option<&str> {
        self.session
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
    }

    pub(crate) fn timeout(&self) -> Duration {
        Duration::from_secs(
            self.timeout_seconds
                .filter(|n| *n > 0)
                .unwrap_or(60)
                .min(MAX_TIMEOUT_SECONDS),
        )
    }

    pub(crate) fn spawn(&self, cwd: &Path, sandbox: Option<&Sandbox>) -> Result<Child, String> {
        let mut command = shell(&self.command, sandbox);
        configure(&mut command, cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| format!("启动命令失败：{error}"))
    }

    pub(crate) async fn collect(
        &self,
        mut child: Child,
        stop: &mut oneshot::Receiver<()>,
        redact: &Redactor,
    ) -> Result<Output, Option<String>> {
        let pid = child.id().expect("new shell has a process ID");
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        let out = Mutex::new(String::new());
        let err = Mutex::new(String::new());
        let budget = Mutex::new((0, false));
        let append_out = |text: String| out.lock().unwrap().push_str(&text);
        let append_err = |text: String| err.lock().unwrap().push_str(&text);
        let mut drain = Box::pin(async {
            tokio::join!(
                stream(stdout, &budget, &append_out),
                stream(stderr, &budget, &append_err)
            );
        });
        // Bound the wait for descendants that inherited the output pipe.
        let wait = async {
            tokio::select! {
                status = child.wait() => {
                    let drained = time::timeout(Duration::from_secs(2), &mut drain).await.is_ok();
                    (status, drained)
                }
                _ = &mut drain => (child.wait().await, true),
            }
        };
        let timeout = self.timeout();
        let result = tokio::select! {
            biased;
            _ = stop => Err(false),
            _ = time::sleep(timeout) => Err(true),
            result = wait => Ok(result),
        };
        drop(drain);

        let complete = matches!(result, Ok((Ok(_), true))) && !budget.into_inner().unwrap().1;
        let mut text = redact.text(out.into_inner().unwrap(), complete);
        let err = redact.text(err.into_inner().unwrap(), complete);
        if !err.is_empty() {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str("[stderr]\n");
            text.push_str(&err);
        }
        let (drained, timed_out, exit_code) = match result {
            Ok((status, drained)) => {
                let status = status.map_err(|error| Some(format!("等待命令结束失败：{error}")))?;
                if !status.success() {
                    text.push_str(&format!("\n[退出码 {}]", status.code().unwrap_or(-1)));
                }
                if !drained {
                    text.push_str("\n（命令已退出，后台进程的输出未收集完毕）");
                }
                (drained, false, Some(status.code().unwrap_or(-1)))
            }
            Err(timed_out) => {
                let _ = tokio::task::spawn_blocking(move || kill_tree(pid)).await;
                let _ = child.start_kill();
                let _ = time::timeout(Duration::from_secs(2), child.wait()).await;
                if !timed_out {
                    return Err(None);
                }
                text.push_str(&format!("\n命令超过 {} 秒，已终止", timeout.as_secs()));
                (false, true, None)
            }
        };
        Ok(Output {
            exit_code,
            text,
            complete: drained && complete,
            timed_out,
        })
    }
}

pub(crate) fn shell(script: &str, sandbox: Option<&Sandbox>) -> Command {
    match sandbox {
        Some(sandbox) => sandbox.command(script),
        None => model_shell(script),
    }
}

pub(crate) fn configure<'a>(command: &'a mut Command, cwd: &Path) -> &'a mut Command {
    for (name, _) in std::env::vars_os() {
        if matches!(
            name.to_string_lossy().to_ascii_uppercase().as_str(),
            "AICLAW_LLM_KEY" | "AICLAW_MASTER_KEY"
        ) {
            command.env_remove(name);
        }
    }
    command
        .current_dir(cwd)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("SSH_ASKPASS_REQUIRE", "never")
        .kill_on_drop(true)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn redacts_full_credentials_and_truncated_prefixes() {
        let redact = Redactor::from_secrets(vec!["本地-access-token".into()]).unwrap();
        assert_eq!(
            redact.text("token 本地-access-token".into(), true),
            "token [REDACTED]"
        );
        assert_eq!(
            redact.text("token 本地-acc".into(), false),
            "token [REDACTED]"
        );
    }

    #[tokio::test]
    async fn timeout_and_stop_terminate_the_shell_process_group() {
        let workspace = tempfile::tempdir().unwrap();
        let input = Input::parse(
            r#"{"command":"sleep 60 & echo $! > child.pid; wait","timeout_seconds":1}"#,
        )
        .unwrap();

        let redact = Redactor::from_secrets(Vec::new()).unwrap();
        for cancel in [true, false] {
            let (sender, mut stop) = oneshot::channel();
            let child = input.spawn(workspace.path(), None).unwrap();
            let path = workspace.path().join("child.pid");
            let child_pid = time::timeout(Duration::from_secs(2), async {
                loop {
                    if let Some(pid) = std::fs::read_to_string(&path)
                        .ok()
                        .and_then(|pid| pid.trim().parse::<i32>().ok())
                    {
                        break pid;
                    }
                    time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            std::fs::remove_file(path).unwrap();
            if cancel {
                sender.send(()).unwrap();
                assert!(matches!(
                    input.collect(child, &mut stop, &redact).await,
                    Err(None)
                ));
            } else {
                let output = input.collect(child, &mut stop, &redact).await.unwrap();
                assert!(output.timed_out);
                assert!(!output.complete);
                drop(sender);
            }
            time::timeout(Duration::from_secs(3), async {
                while unsafe { libc::kill(child_pid, 0) } == 0 {
                    // Orphaned children can briefly remain as zombies before reaping.
                    if cfg!(target_os = "linux")
                        && std::fs::read_to_string(format!("/proc/{child_pid}/stat"))
                            .ok()
                            .and_then(|stat| {
                                stat.rsplit_once(") ")
                                    .map(|(_, rest)| rest.starts_with("Z "))
                            })
                            == Some(true)
                    {
                        break;
                    }
                    time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
        }
    }
}
