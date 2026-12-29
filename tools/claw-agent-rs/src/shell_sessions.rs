use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};

use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout},
    sync::{Mutex as AsyncMutex, OwnedMutexGuard, oneshot},
    time::{self, Instant},
};
use uuid::Uuid;

use crate::{
    command_process::{MAX_OUTPUT, kill_tree},
    command_sandbox::Sandbox,
    command_tool::{Input, Output, Redactor, configure, shell},
};

pub(crate) const SUPPORTED: bool = cfg!(any(target_os = "macos", target_os = "linux"));
const IDLE: Duration = Duration::from_secs(30 * 60);
const MAX_PER_CHAT: usize = 4;
const MAX_TOTAL: usize = 32;

#[derive(Default)]
pub(crate) struct Pool(Mutex<State>);

#[derive(Default)]
struct State {
    closed: bool,
    sessions: HashMap<(String, String), Arc<Slot>>,
}

struct Slot {
    // The desktop exit handler closes this synchronously before the event loop stops.
    pid: Mutex<Option<u32>>,
    shell: Arc<AsyncMutex<Shell>>,
}

pub(crate) struct Lease {
    id: String,
    slot: Arc<Slot>,
    shell: OwnedMutexGuard<Shell>,
}

struct Shell {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    cwd: PathBuf,
    last_used: Instant,
    sandboxed: bool,
}

#[derive(Debug)]
pub(crate) enum RunError {
    Stopped,
    Failed(String),
}

impl Pool {
    pub(crate) fn open(
        &self,
        chat: &str,
        cwd: &Path,
        sandbox: Option<&Sandbox>,
    ) -> Result<Lease, String> {
        let mut state = self.0.lock().unwrap();
        if state.closed || !SUPPORTED {
            return Err("常驻 Shell 不可用".into());
        }
        state.sessions.retain(|_, slot| slot.alive());
        if state.sessions.len() >= MAX_TOTAL
            || state
                .sessions
                .keys()
                .filter(|(owner, _)| owner == chat)
                .count()
                >= MAX_PER_CHAT
        {
            return Err("常驻 Shell 已达到数量上限，请复用已有 Shell".into());
        }
        let id = format!("sh_{}", Uuid::new_v4().simple());
        let (slot, shell) = Slot::start(cwd, sandbox)?;
        state
            .sessions
            .insert((chat.to_owned(), id.clone()), slot.clone());
        let weak = Arc::downgrade(&slot);
        tokio::spawn(async move {
            time::sleep(IDLE).await;
            while let Some(slot) = weak.upgrade() {
                let shell = slot.shell.lock().await;
                let idle = shell.last_used.elapsed();
                if idle >= IDLE {
                    slot.close();
                    break;
                }
                drop(shell);
                drop(slot);
                time::sleep(IDLE - idle).await;
            }
        });
        Ok(Lease { id, slot, shell })
    }

    pub(crate) fn get(&self, chat: &str, id: &str) -> Result<Lease, String> {
        let unavailable = || "常驻 Shell 不存在或已结束，请用 session=\"new\" 新建".to_owned();
        let slot = self
            .0
            .lock()
            .unwrap()
            .sessions
            .get(&(chat.to_owned(), id.to_owned()))
            .filter(|slot| slot.alive())
            .cloned()
            .ok_or_else(unavailable)?;
        let mut shell = slot
            .shell
            .clone()
            .try_lock_owned()
            .map_err(|_| "常驻 Shell 正在执行命令")?;
        if shell.last_used.elapsed() >= IDLE || !matches!(shell.child.try_wait(), Ok(None)) {
            slot.close();
            return Err(unavailable());
        }
        Ok(Lease {
            id: id.to_owned(),
            slot,
            shell,
        })
    }

    pub(crate) fn retire(&self, chats: &[String]) {
        self.0.lock().unwrap().sessions.retain(|(chat, _), slot| {
            if chats.contains(chat) {
                slot.close();
                false
            } else {
                true
            }
        });
    }

    pub(crate) fn clear(&self, shutdown: bool) {
        let mut state = self.0.lock().unwrap();
        state.closed |= shutdown;
        for slot in state.sessions.drain().map(|(_, slot)| slot) {
            slot.close();
        }
    }
}

impl Slot {
    fn start(
        cwd: &Path,
        sandbox: Option<&Sandbox>,
    ) -> Result<(Arc<Self>, OwnedMutexGuard<Shell>), String> {
        let mut command = shell("exec /bin/sh -s 2>&1", sandbox);
        let mut child = configure(&mut command, cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| format!("无法启动常驻 Shell：{error}"))?;
        let pid = child.id();
        let input = child.stdin.take().expect("piped shell stdin");
        let output = BufReader::new(child.stdout.take().expect("piped shell stdout"));
        let shell = Arc::new(AsyncMutex::new(Shell {
            child,
            input,
            output,
            cwd: cwd.to_owned(),
            last_used: Instant::now(),
            sandboxed: sandbox.is_some(),
        }));
        let lease = shell
            .clone()
            .try_lock_owned()
            .expect("new shell is unlocked");
        Ok((
            Arc::new(Slot {
                pid: Mutex::new(pid),
                shell,
            }),
            lease,
        ))
    }

    fn alive(&self) -> bool {
        self.pid.lock().unwrap().is_some()
    }

    fn close(&self) {
        if let Some(pid) = self.pid.lock().unwrap().take() {
            kill_tree(pid);
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                let shell = self.shell.clone();
                runtime.spawn(async move {
                    let _ = time::timeout(Duration::from_secs(2), async {
                        let _ = shell.lock().await.child.wait().await;
                    })
                    .await;
                });
            }
        }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.close();
    }
}

impl Lease {
    pub(crate) fn cwd(&self) -> &Path {
        &self.shell.cwd
    }

    pub(crate) fn sandboxed(&self) -> bool {
        self.shell.sandboxed
    }

    pub(crate) async fn run(
        mut self,
        input: &Input,
        stop: &mut oneshot::Receiver<()>,
        redact: &Redactor,
    ) -> Result<Output, RunError> {
        // An abandoned turn can leave an in-flight frame in the pipe. Drop it with the shell.
        struct CloseOnDrop<'a>(Option<&'a Slot>);
        impl Drop for CloseOnDrop<'_> {
            fn drop(&mut self) {
                if let Some(slot) = self.0 {
                    slot.close();
                }
            }
        }
        let mut cleanup = CloseOnDrop(Some(&self.slot));
        let timeout = input.timeout();
        let result = tokio::select! {
            biased;
            _ = stop => return Err(RunError::Stopped),
            result = time::timeout(timeout, self.shell.evaluate(&input.command)) => result,
        };
        let (text, complete, status, cwd) = match result {
            Ok(Ok(response)) => response,
            Ok(Err(error)) => return Err(RunError::Failed(format!("常驻 Shell 已结束：{error}"))),
            Err(_) => {
                return Ok(Output {
                    text: format!("命令超过 {} 秒，已终止整个常驻 Shell", timeout.as_secs()),
                    complete: true,
                    timed_out: true,
                    exit_code: None,
                });
            }
        };
        self.shell.cwd = cwd;
        self.shell.last_used = Instant::now();
        cleanup.0 = None;
        let mut text = redact.text(text, complete);
        if status != 0 {
            text.push_str(&format!("\n[退出码 {status}]"));
        }
        text.push_str(&format!("\n（常驻 Shell ID：{}）", self.id));
        Ok(Output {
            text,
            complete,
            timed_out: false,
            exit_code: Some(status),
        })
    }
}

impl Shell {
    async fn evaluate(&mut self, command: &str) -> io::Result<(String, bool, i32, PathBuf)> {
        let marker = Uuid::new_v4().simple().to_string();
        let cwd = self
            .cwd
            .to_str()
            .ok_or_else(|| io::Error::other("工作目录不是 UTF-8"))?;
        let quote = |value: &str| format!("'{}'", value.replace('\'', "'\\''"));
        // Verify the physical cwd again before eval. Redirect stdin for the evaluated
        // command so programs cannot consume the shell's protocol stream by accident.
        let frame = format!(
            "if [ \"$(command pwd -P; command printf .)\" = {} ]; then\n  eval {} </dev/null\nelse\n  command printf '%s\\n' '工作目录已变化，命令未执行'\n  false\nfi\ncommand printf '\\000%s\\000%s\\000%s\\000' '{marker}' \"$?\" \"$(command pwd -P; command printf .)\"\n",
            quote(&format!("{cwd}\n.")),
            quote(command),
        );
        self.input.write_all(frame.as_bytes()).await?;
        self.input.flush().await?;

        let mut output = Vec::new();
        let (first, truncated) = self.segment(MAX_OUTPUT).await?;
        let mut complete = !truncated;
        output.extend(first);
        loop {
            let limit = MAX_OUTPUT.saturating_sub(output.len()).max(marker.len());
            let (part, truncated) = self.segment(limit).await?;
            if !truncated && part == marker.as_bytes() {
                break;
            }
            let remaining = MAX_OUTPUT.saturating_sub(output.len());
            complete &= !truncated && part.len() < remaining;
            if remaining > 0 {
                output.push(0);
                output.extend(part.into_iter().take(remaining - 1));
            }
        }
        let (code, code_truncated) = self.segment(16).await?;
        let (cwd, cwd_truncated) = self.segment(32 * 1024).await?;
        let status = std::str::from_utf8(&code)
            .ok()
            .and_then(|text| text.parse::<i32>().ok());
        let cwd = std::str::from_utf8(&cwd)
            .ok()
            .and_then(|text| text.strip_suffix("\n."))
            .map(PathBuf::from);
        let (Some(status), Some(cwd)) = (status, cwd) else {
            return Err(io::Error::other("无效的 Shell 响应"));
        };
        if code_truncated || cwd_truncated || !cwd.is_absolute() {
            return Err(io::Error::other("无效的 Shell 响应"));
        }
        let mut text = String::from_utf8_lossy(&output).into_owned();
        if text.len() > MAX_OUTPUT {
            text.truncate(text.floor_char_boundary(MAX_OUTPUT));
            complete = false;
        }
        Ok((text, complete, status, cwd))
    }

    // Consume up to the NUL delimiter without allocating an unbounded line, even
    // if the command writes a large binary stream or never prints a newline.
    async fn segment(&mut self, max: usize) -> io::Result<(Vec<u8>, bool)> {
        let mut data = Vec::new();
        let mut truncated = false;
        loop {
            let chunk = self.output.fill_buf().await?;
            if chunk.is_empty() {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "进程已退出"));
            }
            let separator = chunk.iter().position(|&byte| byte == 0);
            let stop = separator.unwrap_or(chunk.len());
            let keep = stop.min(max - data.len());
            data.extend_from_slice(&chunk[..keep]);
            truncated |= keep < stop;
            self.output.consume(stop + usize::from(separator.is_some()));
            if separator.is_some() {
                return Ok((data, truncated));
            }
        }
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn persistent_shells_keep_state_and_cleanup_is_scoped_to_the_chat() {
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path().canonicalize().unwrap();
        let child = root.join("quotes ' and newline\n");
        std::fs::create_dir(&child).unwrap();
        let pool = Pool::default();
        let redact = Redactor::new(None).unwrap();
        let (_hold, mut stop) = oneshot::channel();
        let lease = pool.open("first", &root, None).unwrap();
        let id = lease.id.clone();
        let name = child.file_name().unwrap().to_str().unwrap();
        let command = format!(
            "cd \"{name}\"; export FIXTURE='shell state'; fixture() {{ cat; printf '%s' \"$FIXTURE\"; }}; (exit 7)"
        );
        let input = Input::parse(&json!({"command":command,"session":"new"}).to_string()).unwrap();
        let output = lease.run(&input, &mut stop, &redact).await.unwrap();
        assert_eq!(output.exit_code, Some(7));
        assert!(output.text.contains("[退出码 7]"));
        assert!(pool.get("other chat", &id).is_err());
        let lease = pool.get("first", &id).unwrap();
        assert_eq!(lease.cwd(), child);
        let input = Input::parse(r#"{"command":"fixture; printf 'a\\000b'"}"#).unwrap();
        let output = lease.run(&input, &mut stop, &redact).await.unwrap();
        assert!(output.text.starts_with("shell statea\0b"));
        assert!(output.complete);

        let other = pool.open("second", &root, None).unwrap();
        let other_id = other.id.clone();
        drop(other);
        pool.retire(&["first".to_owned()]);
        assert!(pool.get("first", &id).is_err());
        assert!(pool.get("second", &other_id).is_ok());
        pool.clear(true);
        assert!(pool.get("second", &other_id).is_err());
        assert!(pool.open("new", &root, None).is_err());
    }

    #[tokio::test]
    async fn persistent_shell_bounds_unbroken_output_and_recovers_after_nonzero_exit() {
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path().canonicalize().unwrap();
        let pool = Pool::default();
        let lease = pool.open("first", &root, None).unwrap();
        let id = lease.id.clone();
        let redact = Redactor::new(None).unwrap();
        let (_hold, mut stop) = oneshot::channel();
        let verbose =
            Input::parse(r#"{"command":"yes x | head -c 2000200 | tr -d '\\n'; (exit 3)"}"#)
                .unwrap();
        let response = lease.run(&verbose, &mut stop, &redact).await.unwrap();
        assert!(!response.complete);
        assert!(response.text.len() < MAX_OUTPUT + 120);
        assert!(response.text.contains("[退出码 3]"));
        let lease = pool.get("first", &id).unwrap();
        let response = lease
            .run(
                &Input::parse(r#"{"command":"printf end"}"#).unwrap(),
                &mut stop,
                &redact,
            )
            .await
            .unwrap();
        assert!(response.complete);
        assert!(response.text.starts_with("end\n"));
    }

    #[tokio::test]
    async fn timeout_and_stop_invalidate_the_persistent_shell() {
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path().canonicalize().unwrap();
        let redact = Redactor::new(None).unwrap();
        let pool = Pool::default();

        for cancel in [false, true] {
            let lease = pool.open("chat", &root, None).unwrap();
            let id = lease.id.clone();
            let (sender, mut stop) = oneshot::channel();
            let input = Input::parse(
                r#"{"command":"printf started > ready; sleep 60","timeout_seconds":1}"#,
            )
            .unwrap();
            let run = lease.run(&input, &mut stop, &redact);
            let ready = root.join("ready");
            let result = if cancel {
                let send_stop = async {
                    time::timeout(Duration::from_millis(800), async {
                        while !ready.exists() {
                            time::sleep(Duration::from_millis(10)).await;
                        }
                    })
                    .await
                    .unwrap();
                    sender.send(()).unwrap();
                };
                let (result, ()) = tokio::join!(run, send_stop);
                result
            } else {
                let result = run.await;
                drop(sender);
                result
            };
            assert!(ready.is_file());
            std::fs::remove_file(ready).unwrap();
            if cancel {
                assert!(matches!(result, Err(RunError::Stopped)));
            } else {
                assert!(result.unwrap().timed_out);
            }
            assert!(pool.get("chat", &id).is_err());
        }
    }
}
