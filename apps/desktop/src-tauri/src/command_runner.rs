use std::{
    collections::HashMap,
    path::Path,
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use aiclaw_app_server::command_process::{kill_tree, shell, stream};
use serde_json::json;
use tauri::{Emitter, WebviewWindow};

pub(crate) const EVENT: &str = "aiclaw://command";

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
    use aiclaw_app_server::command_process::MAX_OUTPUT;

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
