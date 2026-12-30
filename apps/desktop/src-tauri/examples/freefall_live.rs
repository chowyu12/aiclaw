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
            atomic::{AtomicUsize, Ordering},
        },
    };
    enum Input {
        Click(i64, i64, i64, i64),
        Type,
    }
    impl Input {
        fn accepts(&self, line: &str) -> bool {
            match self {
                Input::Type => line == r#"type "Maple""#,
                Input::Click(x, y, w, h) => {
                    let parts: Vec<_> = line.split_ascii_whitespace().collect();
                    if let ["click", a, b] = parts.as_slice()
                        && let (Ok(a), Ok(b)) = (a.parse::<i64>(), b.parse::<i64>())
                    {
                        return (*x..*x + *w).contains(&a) && (*y..*y + *h).contains(&b);
                    }
                    false
                }
            }
        }
    }
    struct Target {
        native: Embedded,
        pid: u64,
        steps: AtomicUsize,
        allowed: Vec<Input>,
    }
    impl NativeFreefall for Target {
        fn stabilize_capture(&self) -> bool {
            self.native.stabilize_capture()
        }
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
            let index = self.steps.load(Ordering::SeqCst);
            if !self
                .allowed
                .get(index)
                .is_some_and(|step| step.accepts(line))
            {
                println!(
                    "Rejected step {} verb {:?}",
                    index + 1,
                    line.split_ascii_whitespace().next()
                );
                return Err("fixture rejected unexpected action".into());
            }
            self.steps.fetch_add(1, Ordering::SeqCst);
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
        let variant = args.next();
        if !matches!(variant.as_deref(), None | Some("direct" | "brain" | "auto")) {
            return Err("invalid route".into());
        }
        let auto = variant.as_deref() == Some("auto");
        let benchmark = variant.is_some();
        let direct = variant.as_deref() == Some("direct");
        let task = args.next().unwrap_or_default();
        let bridge = Embedded::new(Some(resources.clone()));
        if bridge.status()["available"] != true {
            return Err("host permissions unavailable".into());
        }
        let search = Input::Click(345, 93, 69, 25);
        let allowed = match task.as_str() {
            "archive" => {
                // Test-only guard, outside the timed turn. Neither model sees this lookup.
                let (bytes, rows) = bridge.task_capture("FixtureApp")?;
                bridge.cancel();
                if bytes.get(..8) != Some(&u64::to_le_bytes(pid)[..]) {
                    return Err("wrong fixture".into());
                }
                let r = rows
                    .iter()
                    .find(|r| r["title"] == "Archive" && r["clickable"] == true)
                    .ok_or("no Archive button")?;
                vec![Input::Click(
                    r["x"].as_i64().unwrap(),
                    r["y"].as_i64().unwrap(),
                    r["w"].as_i64().unwrap(),
                    r["h"].as_i64().unwrap(),
                )]
            }
            "type" => vec![Input::Click(24, 93, 308, 25), Input::Type, search],
            "empty" | "" => vec![search],
            _ => return Err("unknown benchmark task".into()),
        };
        let native = Arc::new(Target {
            native: bridge,
            pid,
            steps: AtomicUsize::new(0),
            allowed,
        });
        let host = Freefall::new(native.clone());
        let host = if direct {
            host
        } else {
            host.with_brain(EmbeddedBrain::from_resources(Some(resources)).ok_or("missing brain")?)
        };
        let tmp = tempfile::tempdir()?;
        let rt = Runtime::new(tmp.path().join("agent"), Some(db)).with_computer(Arc::new(host));
        let dispatch = |method: &str, params: Value| {
            rt.dispatch(
                json!({"jsonrpc":"2.0","id":1,"method":method,"params":params})
                    .to_string()
                    .as_bytes(),
            )
        };
        let start = dispatch(
            "session/start",
            json!({
                "workdir":tmp.path(),"approvalPolicy":"always","modelSeesImages":true,
                "model":{"providerId":provider,"model":model}
            }),
        )
        .response
        .unwrap();
        let session = start["result"]["sessionId"]
            .as_str()
            .ok_or_else(|| start["error"]["message"].to_string())?;
        let goal = "Use click #N on the numbered Search button once with the input empty. The visible result should be Type something first. Do not type anything.";
        let instruction = format!(
            "Desktop integration test. Call computer_run_task exactly once with app FixtureApp and goal: {goal} Do not use other tools. Do not retry. Report the result."
        );
        let instruction = if benchmark {
            let goal = match task.as_str() {
                "empty" => {
                    "With the input empty, click the Search button once. Do not type anything."
                }
                "archive" => {
                    "Click the Archive button in the main window once without opening any menus."
                }
                _ => {
                    "Click the Search text field, type exactly Maple, then click the Search button once. Do not use Return."
                }
            };
            let route = if auto {
                "Use only the available desktop tools."
            } else if direct {
                "Use only computer_observe and computer_act."
            } else {
                "Use only computer_run_task, exactly once."
            };
            format!(
                "Desktop integration test in FixtureApp. {route} Goal: {goal} Verify the visible result after the operation. Do not retry. Report the result in one short sentence."
            )
        } else {
            instruction
        };
        let clock = std::time::Instant::now();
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
        let mut approvals = 0;
        let mut observations = 0;
        let mut failed = false;
        let mut usage = Value::Null;
        let mut elapsed = 0;
        while let Some(event) = events.recv().await {
            let p = &event["params"];
            match event["method"].as_str() {
                Some("approval/request") => {
                    let detail = p["detail"].as_str().unwrap_or("");
                    let approved = if direct
                        || (auto && !delegated && !detail.starts_with("委托 Freefall"))
                    {
                        detail.starts_with("读取「FixtureApp」的应用画面")
                            || detail.starts_with("重新核对「FixtureApp」画面并执行后台操作")
                    } else if detail.starts_with("委托 Freefall 在「FixtureApp」") && !delegated
                    {
                        delegated = true;
                        true
                    } else {
                        delegated
                            && detail.starts_with("桌面任务：")
                            && detail.contains("「FixtureApp」")
                    };
                    approvals += 1;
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
                    failed |= item["toolFailed"] == true;
                    let result: serde_json::Value =
                        serde_json::from_str(item["toolResult"].as_str().unwrap_or_default())
                            .unwrap_or_default();
                    completed = result["status"] == "completed"
                        && result["steps"] == native.allowed.len()
                        && (benchmark || result["axClicks"] == 1)
                        && result["app"] == "FixtureApp";
                }
                Some("item/completed") if (direct || auto) && p["item"]["kind"] == "toolCall" => {
                    let item = &p["item"];
                    failed |= item["toolFailed"] == true;
                    if item["toolFailed"] == true {
                        println!(
                            "Tool failure: {}",
                            item["toolResult"]
                                .as_str()
                                .unwrap_or("")
                                .chars()
                                .take(160)
                                .collect::<String>()
                        );
                    }
                    if item["toolName"] == "computer_observe"
                        && item["toolFailed"] != true
                        && native.steps.load(Ordering::SeqCst) == native.allowed.len()
                    {
                        observations += 1;
                    }
                }
                Some("turn/completed") => {
                    elapsed = clock.elapsed().as_millis();
                    usage = p["usage"].clone();
                    failed |= !p["error"].is_null();
                    println!("Turn: {} {}", p["status"], p["error"]);
                    break;
                }
                Some("error") => println!("Error: {}", p["message"]),
                _ => {}
            }
        }
        handle.await?;
        let steps = native.steps.load(Ordering::SeqCst);
        if benchmark {
            // turn/completed includes the planner and verifier. Adding tool
            // usage again would count those requests twice.
            let verified = if !delegated {
                observations > 0
            } else {
                completed
            };
            println!(
                "BENCH {}",
                json!({"usage":usage,"ms":elapsed,"approvals":approvals,
                       "delegated":delegated,"steps":steps,"verified":verified,"failed":failed})
            );
            return Ok(());
        }
        if !completed || steps != 1 {
            return Err("missing verified search".into());
        }
        Ok(())
    }
}
