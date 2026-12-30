// Live macOS probe. No model-selected input can leave this one disposable fixture.
#[cfg(target_os = "macos")]
#[path = "../src/freefall.rs"]
#[allow(dead_code)]
mod freefall;
#[cfg(target_os = "macos")]
#[path = "../src/freefall_brain.rs"]
mod freefall_brain;
#[cfg(not(target_os = "macos"))]
fn main() {}
#[cfg(target_os = "macos")]
fn main() {
    let app =
        objc2_app_kit::NSApplication::sharedApplication(objc2::MainThreadMarker::new().unwrap());
    std::thread::spawn(|| {
        let result = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(probe::run());
        if let Err(e) = &result {
            eprintln!("Live probe failed: {e}");
        }
        std::process::exit(i32::from(result.is_err()));
    });
    app.run();
}

#[cfg(target_os = "macos")]
mod probe {
    use super::{freefall::Embedded, freefall_brain::EmbeddedBrain};
    use aiclaw_app_server::{
        computer::{Freefall, NativeFreefall},
        runtime::Runtime,
    };
    use serde_json::{Value, json};
    use std::{
        path::PathBuf,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
    };
    struct Target {
        native: Embedded,
        pid: u64,
        clicked: AtomicBool,
    }
    impl NativeFreefall for Target {
        fn status(&self) -> Value {
            self.native.status()
        }
        fn capture(&self, app: &str) -> Result<Vec<u8>, String> {
            if app != "FixtureApp" {
                return Err("not fixture".into());
            }
            let bytes = self.native.capture(app)?;
            if bytes.get(..8) != Some(&self.pid.to_le_bytes()[..]) {
                return Err("wrong pid".into());
            }
            Ok(bytes)
        }
        fn task_capture(&self, app: &str) -> Result<(Vec<u8>, Vec<Value>), String> {
            if app != "FixtureApp" {
                return Err("not fixture".into());
            }
            let (bytes, rows) = self.native.task_capture(app)?;
            if bytes.get(..8) != Some(&self.pid.to_le_bytes()[..]) {
                return Err("wrong pid".into());
            }
            let search = rows
                .iter()
                .find(|r| r["title"] == "Search" && r["clickable"] == true)
                .ok_or("missing AX search")?;
            println!(
                "AX controls: {}, Search #{}; readback {}",
                rows.len(),
                search["n"],
                rows.iter().any(|r| r["value"] == "Type something first"
                    || r["title"] == "Type something first")
            );
            Ok((bytes, rows))
        }
        fn apply(&self, line: &str) -> Result<(), String> {
            let mut parts = line.split_ascii_whitespace();
            if parts.next() != Some("click")
                || !matches!(
                    parts.next().and_then(|s| s.parse::<u32>().ok()),
                    Some(345..=413)
                )
                || !matches!(
                    parts.next().and_then(|s| s.parse::<u32>().ok()),
                    Some(93..=117)
                )
                || parts.next().is_some()
                || self.clicked.swap(true, Ordering::SeqCst)
            {
                return Err("fixture permits only one Search click".into());
            }
            println!("Native dispatch: {line}");
            self.native.apply(line)
        }
        fn cancel(&self) {
            self.native.cancel()
        }
    }
    pub async fn run() -> Result<(), Box<dyn std::error::Error>> {
        let mut args = std::env::args().skip(1);
        let pid = args.next().unwrap().parse()?;
        let db = PathBuf::from(args.next().unwrap());
        let provider: i64 = args.next().unwrap().parse()?;
        let model = args.next().unwrap();
        let resources = std::env::current_exe()?
            .parent()
            .unwrap()
            .join("../Resources")
            .canonicalize()?;
        let native = Arc::new(Target {
            native: Embedded::new(Some(resources.clone())),
            pid,
            clicked: AtomicBool::new(false),
        });
        if native.status()["available"] != true {
            return Err("host permissions unavailable".into());
        }
        let host = Freefall::new(native.clone())
            .with_brain(EmbeddedBrain::from_resources(Some(resources)).ok_or("missing brain")?);
        let tmp = tempfile::tempdir()?;
        let rt = Runtime::new(tmp.path().join("agent"), Some(db)).with_computer(Arc::new(host));
        let dispatch = |method: &str, params: Value| {
            rt.dispatch(
                json!({"jsonrpc":"2.0","id":1,"method":method,"params":params})
                    .to_string()
                    .as_bytes(),
            )
        };
        let start=dispatch("session/start",json!({"workdir":tmp.path(),"approvalPolicy":"always","modelSeesImages":true,"model":{"providerId":provider,"model":model}})).response.unwrap();
        let session = start["result"]["sessionId"]
            .as_str()
            .ok_or_else(|| start["error"]["message"].to_string())?;
        let goal = "Use click #N on the numbered Search button once with the input empty. The visible result should be Type something first. Do not type anything.";
        let instruction = format!(
            "Desktop integration test. Call computer_run_task exactly once with app FixtureApp and goal: {goal} Do not use other tools. Do not retry. Report the result."
        );
        let turn = dispatch(
            "turn/start",
            json!({"sessionId":session,"text":instruction}),
        );
        let pending = turn
            .pending
            .ok_or_else(|| turn.response.unwrap()["error"]["message"].to_string())?;
        let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
        let handle = tokio::spawn(pending.run(Arc::new(move |e| {
            let _ = tx.send(e);
        })));
        let mut completed = false;
        let mut delegated = false;
        while let Some(event) = events.recv().await {
            let p = &event["params"];
            match event["method"].as_str() {
                Some("approval/request") => {
                    let detail = p["detail"].as_str().unwrap_or("");
                    let approved =
                        if detail.starts_with("委托 Freefall 在「FixtureApp」") && !delegated {
                            delegated = true;
                            true
                        } else {
                            delegated
                                && detail.starts_with("桌面任务：")
                                && detail.contains("「FixtureApp」")
                        };
                    println!("Approval: {} {approved}", p["title"]);
                    dispatch(
                        "approval/respond",
                        json!({"id":event["id"],"approved":approved}),
                    );
                }
                Some("item/completed") if p["item"]["toolName"] == "computer_run_task" => {
                    let item = &p["item"];
                    println!(
                        "Task result: {}",
                        item.to_string().chars().take(800).collect::<String>()
                    );
                    let result: serde_json::Value =
                        serde_json::from_str(item["toolResult"].as_str().unwrap_or_default()).unwrap_or_default();
                    completed = result["status"] == "completed"
                        && result["steps"] == 1
                        && result["axClicks"] == 1
                        && result["app"] == "FixtureApp";
                }
                Some("turn/completed") => {
                    println!("Turn: {} {}", p["status"], p["error"]);
                    break;
                }
                Some("error") => println!("Error: {}", p["message"]),
                _ => {}
            }
        }
        handle.await?;
        if !completed || !native.clicked.load(Ordering::SeqCst) {
            return Err("missing verified search".into());
        }
        Ok(())
    }
}
