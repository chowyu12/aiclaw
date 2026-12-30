// One CPython interpreter per process. A bounded request/reply channel is the
// only interface between the planner and the active Rust turn.
use aiclaw_app_server::computer::{Brain, BrainRequest, BrainSession};
use serde_json::Value;
use std::{
    cell::RefCell,
    path::PathBuf,
    sync::{Arc, OnceLock, mpsc},
};
use tokio::sync::{mpsc as queue, oneshot};

struct Job(Value, queue::Sender<BrainRequest>);
struct Worker {
    incoming: mpsc::Receiver<Job>,
    active: Option<queue::Sender<BrainRequest>>,
}

thread_local! {static WORKER:RefCell<Option<Worker>>=const {RefCell::new(None)};}
static JOBS: OnceLock<Result<mpsc::SyncSender<Job>, String>> = OnceLock::new();
const FAILED: &str = "内置 Freefall Brain 不可用";
#[cfg(target_os = "macos")]
const LIB: &str = "python/lib/libpython3.13.dylib";
#[cfg(target_os = "linux")]
const LIB: &str = "python/lib/libpython3.13.so.1.0";
#[cfg(windows)]
const LIB: &str = "python/python313.dll";

pub struct EmbeddedBrain(PathBuf);

impl EmbeddedBrain {
    pub fn from_resources(resources: Option<PathBuf>) -> Option<Arc<dyn Brain>> {
        let root = resources?.join("freefall/brain");
        if !root.is_absolute() || !root.join(LIB).is_file() || !root.join("worker.py").is_file() {
            return None;
        }
        Some(Arc::new(Self(root)))
    }
}
impl Brain for EmbeddedBrain {
    fn start(&self, task: Value) -> Result<BrainSession, String> {
        let jobs = JOBS
            .get_or_init(|| {
                let (tx, rx) = mpsc::sync_channel(1);
                let root = self.0.clone();
                std::thread::Builder::new()
                    .name("freefall-brain".into())
                    .spawn(move || {
                        WORKER.with(|w| {
                            w.replace(Some(Worker {
                                incoming: rx,
                                active: None,
                            }))
                        });
                        if launch(root).is_err() {
                            eprintln!("{FAILED}");
                        }
                    })
                    .map_err(|_| FAILED.to_owned())?;
                Ok(tx)
            })
            .as_ref()
            .map_err(Clone::clone)?;
        let (tx, rx) = queue::channel(1);
        jobs.try_send(Job(task, tx)).map_err(|err| match err {
            mpsc::TrySendError::Full(_) => "已有桌面委托正在等待执行",
            mpsc::TrySendError::Disconnected(_) => FAILED,
        })?;
        Ok(rx)
    }
}

impl Worker {
    fn exchange(&mut self, input: &[u8]) -> Option<Value> {
        if input.is_empty() {
            self.active = None;
            loop {
                let Job(task, tx) = self.incoming.recv().ok()?;
                if !tx.is_closed() {
                    self.active = Some(tx);
                    return Some(task);
                }
            }
        }
        let (reply, rx) = oneshot::channel();
        let message = serde_json::from_slice(input).ok()?;
        self.active
            .as_ref()?
            .blocking_send(BrainRequest { message, reply })
            .ok()?;
        rx.blocking_recv().ok()
    }
}

// SAFETY: only the bundled worker calls this on the interpreter thread with
// owned ctypes buffers. Do not hold Python pointers across the call.
unsafe extern "C" fn exchange(input: *const u8, n: usize, out: *mut u8, capacity: usize) -> isize {
    std::panic::catch_unwind(|| {
        if n > 512 * 1024 || input.is_null() || out.is_null() {
            return None;
        }
        let request = unsafe { std::slice::from_raw_parts(input, n) };
        let response = WORKER.with(|w| w.borrow_mut().as_mut()?.exchange(request))?;
        let bytes = serde_json::to_vec(&response).ok()?;
        if bytes.len() > capacity {
            return None;
        }
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), out, bytes.len()) };
        Some(bytes.len() as isize)
    })
    .ok()
    .flatten()
    .unwrap_or(-1)
}

fn launch(root: PathBuf) -> Result<(), String> {
    #[cfg(unix)]
    type Entry = unsafe extern "C" fn(i32, *mut *mut std::ffi::c_char) -> i32;
    #[cfg(windows)]
    type Entry = unsafe extern "C" fn(i32, *mut *mut u16) -> i32;
    let executable = if cfg!(windows) {
        "python/python.exe"
    } else {
        "python/bin/python3.13"
    };
    let args = [
        root.join(executable).display().to_string(),
        "-I".into(),
        "-S".into(),
        "-B".into(),
        root.join("worker.py").display().to_string(),
        (exchange as *const () as usize).to_string(),
    ];
    #[cfg(windows)]
    let args: Vec<Vec<u16>> = args
        .iter()
        .map(|s| s.encode_utf16().chain([0]).collect())
        .collect();
    #[cfg(unix)]
    let args: Vec<_> = args
        .into_iter()
        .map(|arg| std::ffi::CString::new(arg).unwrap())
        .collect();
    let mut argv: Vec<_> = args.iter().map(|s| s.as_ptr().cast_mut()).collect();
    argv.push(std::ptr::null_mut());
    // SAFETY: fixed CPython ABI from application resources. Never search PATH
    // or import from the user's environment. Keep CPython loaded until exit.
    unsafe {
        #[cfg(unix)]
        let lib = libloading::os::unix::Library::open(
            Some(root.join(LIB)),
            libc::RTLD_NOW | libc::RTLD_GLOBAL,
        )
        .map_err(|_| FAILED)?;
        #[cfg(windows)]
        let lib = libloading::Library::new(root.join(LIB)).map_err(|_| FAILED)?;
        // The host executable is outside the runtime. Use wide paths even
        // for installations under a non-ASCII Windows account name.
        #[cfg(windows)]
        let entry = {
            use std::os::windows::ffi::OsStrExt;
            let home: Vec<_> = root
                .join("python")
                .as_os_str()
                .encode_wide()
                .chain([0])
                .collect();
            let set_home = lib
                .get::<unsafe extern "C" fn(*const u16)>(b"Py_SetPythonHome\0")
                .map_err(|_| FAILED)?;
            set_home(home.as_ptr());
            *lib.get::<Entry>(b"Py_Main\0").map_err(|_| FAILED)?
        };
        #[cfg(unix)]
        let entry = *lib.get::<Entry>(b"Py_BytesMain\0").map_err(|_| FAILED)?;
        std::mem::forget(lib);
        entry(args.len() as i32, argv.as_mut_ptr());
    }
    Err(FAILED.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Duration;
    static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[tokio::test]
    #[ignore = "requires the built Freefall Brain resources"]
    async fn packaged_brain_recovers_after_revoked_turns() {
        let _guard = SERIAL.lock().await;
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let brain =
            EmbeddedBrain::from_resources(Some(root)).expect("build the embedded runtime first");
        for stop_at in ["observe", "plan", "act", "finish"] {
            let mut rx = brain
                .start(json!({"app":"FixtureApp","goal":"Click the search button"}))
                .unwrap();
            let mut acted = false;
            loop {
                let req = tokio::time::timeout(Duration::from_secs(8), rx.recv())
                    .await
                    .expect("worker stalled")
                    .expect("worker exited");
                let op = req.message["op"].as_str().unwrap();
                if op == stop_at {
                    if op == "finish" {
                        assert!(acted);
                        assert_eq!(req.message["status"], "unverified");
                    }
                    break;
                }
                let reply = match op {
                    "observe" => json!({"jpeg":"/9j/2Q==","width":436,"height":388}),
                    "plan" => json!({"line":if acted {"done \"ok\""}else{"click 375 105"}}),
                    "act" => {
                        assert!(!acted);
                        acted = true;
                        json!({"ok":true})
                    }
                    _ => panic!("unexpected worker event {op}"),
                };
                req.reply.send(reply).unwrap();
            }
        }
    }

    #[tokio::test]
    #[ignore = "requires the built Freefall Brain resources"]
    async fn packaged_brain_uses_ax_anchor_and_diffs() {
        let _guard = SERIAL.lock().await;
        let brain =
            EmbeddedBrain::from_resources(Some(PathBuf::from(env!("CARGO_MANIFEST_DIR")))).unwrap();
        let mut rx = brain
            .start(json!({"app":"FixtureApp","goal":"Click Search once"}))
            .unwrap();
        let mut acted = false;
        loop {
            let req = tokio::time::timeout(Duration::from_secs(10), rx.recv())
                .await
                .unwrap()
                .unwrap();
            let reply = match req.message["op"].as_str().unwrap() {
                "observe" => {
                    json!({"frame_id":if acted {"second"}else{"first"},"jpeg":"/9j/2Q==","width":436,"height":388,
                     "elements":[{"n":1,"role":"AXButton","title":"Search","x":345,"y":93,"w":60,"h":24},
                                 {"n":2,"role":"AXButton","title":"Another control","x":30,"y":42,"w":30,"h":20},
                                 {"n":3,"role":"AXStaticText","title":if acted {"Found"}else{"Ready"},"x":30,"y":140,"w":80,"h":20}]})
                }
                "plan" => {
                    let prompt = req.message["prompt"].as_str().unwrap();
                    assert!(prompt.contains("Search") && prompt.contains("#1"));
                    assert!(!prompt.starts_with("system:"), "host supplies a single command grammar");
                    if acted {
                        assert!(
                            prompt.contains("diff vs turn 1 anchor")
                                && prompt.contains("~#3")
                                && prompt.contains("Found")
                        );
                        break;
                    }
                    json!({"line":"click #1"})
                }
                "act" => {
                    assert!(!acted);
                    assert_eq!(req.message["line"], "press #1");
                    acted = true;
                    json!({"ok":true})
                }
                _ => panic!("unexpected event {:?}", req.message),
            };
            req.reply.send(reply).unwrap();
        }
    }
}
