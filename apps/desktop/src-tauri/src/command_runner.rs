use std::{
    collections::HashMap,
    path::Path,
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use serde_json::json;
use tauri::{Emitter, WebviewWindow};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
};

pub(crate) const EVENT: &str = "aiclaw://command";
const MAX_OUTPUT: usize = 1_000_000;

#[derive(Clone, Default)]
pub(crate) struct Runner(Arc<Mutex<Jobs>>);

#[derive(Default)]
struct Jobs {
    running: HashMap<String, Job>,
    closed: bool,
}

struct Job {
    session: String,
    pid: u32,
    stopped: Arc<AtomicBool>,
}

impl Runner {
    pub(crate) fn start(
        &self,
        window: WebviewWindow,
        id: String,
        session: String,
        text: &str,
        cwd: &Path,
    ) -> Result<(), String> {
        if id.is_empty()
            || id.len() > 100
            || !id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            || session.is_empty()
            || text.trim().is_empty()
            || text.len() > 100_000
            || text.contains('\0')
        {
            return Err("无效的命令请求".into());
        }
        let mut jobs = self.0.lock().map_err(|_| "无法启动命令")?;
        if jobs.closed {
            return Err("应用正在退出".into());
        }
        if jobs.running.contains_key(&id) || jobs.running.len() >= 20 {
            return Err("命令已在运行，或已达到并发上限".into());
        }
        let mut child = shell(text)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| error.to_string())?;
        let pid = child.id().ok_or("无法获取命令进程")?;
        let stopped = Arc::new(AtomicBool::new(false));
        jobs.running.insert(
            id.clone(),
            Job {
                session: session.clone(),
                pid,
                stopped: stopped.clone(),
            },
        );
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let runner = self.clone();
        tauri::async_runtime::spawn(async move {
            let output = |text: String| {
                let _ = window.emit_to(
                    window.label(),
                    EVENT,
                    json!({"id":id,"sessionId":session,"type":"output","text":text}),
                );
            };
            let budget = Mutex::new((0usize, false));
            tokio::join!(
                stream(stdout, &budget, &output),
                stream(stderr, &budget, &output),
            );
            let status = child.wait().await;
            if budget.into_inner().unwrap().1 {
                output("\n[Output truncated after 1,000,000 bytes]\n".into());
            }
            runner.0.lock().unwrap().running.remove(&id);
            let code = status.as_ref().ok().and_then(|status| status.code());
            let error = status.err().map(|error| error.to_string());
            let _ = window.emit_to(
                window.label(),
                EVENT,
                json!({
                    "id":id,"sessionId":session,"type":"exit","code":code,
                    "stopped":stopped.load(Ordering::Acquire),"error":error,
                }),
            );
        });
        Ok(())
    }

    pub(crate) fn stop(&self, id: &str, session: &str) -> bool {
        let Ok(jobs) = self.0.lock() else {
            return false;
        };
        let Some(job) = jobs.running.get(id).filter(|job| job.session == session) else {
            return false;
        };
        job.stopped.store(true, Ordering::Release);
        kill_tree(job.pid);
        true
    }

    pub(crate) fn stop_all(&self) {
        if let Ok(mut jobs) = self.0.lock() {
            jobs.closed = true;
            for job in jobs.running.values() {
                job.stopped.store(true, Ordering::Release);
                kill_tree(job.pid);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn direct_command_runs_in_workspace_and_reports_bounded_unicode() {
        let workspace = tempfile::tempdir().unwrap();
        std::fs::write(workspace.path().join("proof.txt"), "fixture text").unwrap();
        let script = if cfg!(windows) {
            "type proof.txt"
        } else {
            "cat proof.txt"
        };
        let output = shell(script)
            .current_dir(workspace.path())
            .output()
            .await
            .unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"fixture text");

        let used = Mutex::new((MAX_OUTPUT - 4, false));
        let output = Mutex::new(String::new());
        stream("界面".as_bytes(), &used, &|text| {
            output.lock().unwrap().push_str(&text)
        })
        .await;
        assert_eq!(output.into_inner().unwrap(), "界");
        assert_eq!(used.into_inner().unwrap(), (MAX_OUTPUT - 1, true));

        #[cfg(unix)]
        {
            let mut child = shell("sleep 30 & wait").kill_on_drop(true).spawn().unwrap();
            kill_tree(child.id().unwrap());
            let status = tokio::time::timeout(std::time::Duration::from_secs(3), child.wait())
                .await
                .unwrap()
                .unwrap();
            assert!(!status.success());
        }
    }
}

async fn stream(
    mut input: impl AsyncRead + Unpin,
    budget: &Mutex<(usize, bool)>,
    notify: &impl Fn(String),
) {
    let mut data = [0; 8192];
    let mut pending = Vec::new();
    loop {
        let count = input.read(&mut data).await.unwrap_or_default();
        pending.extend_from_slice(&data[..count]);
        // Keep an incomplete UTF-8 character for the next pipe read.
        let end = match std::str::from_utf8(&pending) {
            Err(error) if count != 0 && error.error_len().is_none() => error.valid_up_to(),
            _ => pending.len(),
        };
        if end != 0 {
            let text = String::from_utf8_lossy(&pending[..end]);
            let mut limit = budget.lock().unwrap();
            let mut length = (MAX_OUTPUT - limit.0).min(text.len());
            while !text.is_char_boundary(length) {
                length -= 1;
            }
            limit.0 += length;
            limit.1 |= length < text.len();
            if length != 0 {
                notify(text[..length].into());
            }
            pending.drain(..end);
        }
        if count == 0 {
            break;
        }
    }
}

#[cfg(unix)]
fn shell(text: &str) -> Command {
    let program = std::env::var_os("SHELL")
        .filter(|value| Path::new(value).is_absolute())
        .unwrap_or_else(|| "/bin/sh".into());
    let mut command = Command::new(program);
    command.arg("-c").arg(text).process_group(0);
    command
}

#[cfg(windows)]
fn shell(text: &str) -> Command {
    let mut command = Command::new(system_executable("cmd.exe"));
    command
        .args(["/d", "/s", "/c"])
        .raw_arg(format!("\"{text}\""))
        .creation_flags(0x08000000);
    command
}

#[cfg(windows)]
fn system_executable(name: &str) -> std::path::PathBuf {
    std::env::var_os("SystemRoot")
        .map(std::path::PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| "C:\\Windows".into())
        .join("System32")
        .join(name)
}

#[cfg(unix)]
fn kill_tree(pid: u32) {
    // The shell owns a separate process group, so its descendants stop with it.
    unsafe {
        libc::kill(-(pid as i32), libc::SIGKILL);
    }
}

#[cfg(windows)]
fn kill_tree(pid: u32) {
    use std::os::windows::process::CommandExt;
    let _ = std::process::Command::new(system_executable("taskkill.exe"))
        .args(["/pid", &pid.to_string(), "/t", "/f"])
        .creation_flags(0x08000000)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}
