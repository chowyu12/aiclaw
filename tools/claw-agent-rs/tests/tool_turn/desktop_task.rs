use super::*;
use aiclaw_app_server::computer::{Brain, BrainRequest, BrainSession, Freefall, NativeFreefall};
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Clone, Copy, PartialEq, Debug)]
enum Case {
    Budget,
    Success,
    Decline,
    Stop,
    Unverified,
    Altered,
    ProcessChanged,
    CancelModel,
    Ax,
    Local,
    Switch,
    NoChecker,
    Contradiction,
    Stale,
    Unchanged,
    Disabled,
}

fn goal(case: Case) -> &'static str {
    if case == Case::Switch {
        return r#"Enable Sync. Expected AX: {"kind":"checked","title":"Sync","checked":true}"#;
    }
    if matches!(case, Case::Local | Case::NoChecker | Case::Contradiction) {
        "search. Expected result: Saved"
    } else {
        "search"
    }
}

struct TestBrain(Case);
impl Brain for TestBrain {
    fn start(&self, task: Value) -> Result<BrainSession, String> {
        assert_eq!(task, json!({"app":"FixtureApp","goal":goal(self.0)}));
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        let case = self.0;
        tokio::spawn(async move {
            let ask = |message| {
                let tx = tx.clone();
                async move {
                    let (reply, rx) = tokio::sync::oneshot::channel();
                    tx.send(BrainRequest { message, reply }).await.ok()?;
                    rx.await.ok()
                }
            };
            for _ in 0..2 {
                let frame = ask(json!({"op":"observe"})).await?;
                assert!(!frame.to_string().contains("private-marker"));
                let plan = ask(json!({"op":"plan","prompt":"test planner"})).await?;
                if plan["line"] == "press #7" {
                    ask(json!({"op":"act","line":"press #7"})).await?;
                } else if plan["line"] == "click 1 1" {
                    let line = if case == Case::Altered {
                        "click 2 2"
                    } else {
                        "click 1 1"
                    };
                    ask(json!({"op":"act","line":line})).await?;
                }
            }
            ask(json!({
                "op":"finish","status":if matches!(case, Case::Local|Case::Switch) { "done" } else { "unverified" },
                "noVisualChecker":case == Case::NoChecker, "summary":"done"
            }))
            .await
        });
        Ok(rx)
    }
}

struct Native {
    captures: AtomicUsize,
    inputs: AtomicUsize,
    case: Case,
}
impl NativeFreefall for Native {
    fn status(&self) -> Value {
        json!({"available":true})
    }
    fn capture(&self, app: &str) -> Result<Vec<u8>, String> {
        assert_eq!(app, "FixtureApp");
        let count = self.captures.fetch_add(1, Ordering::SeqCst);
        let mut bytes = vec![0; 24];
        if self.case == Case::ProcessChanged && count >= 2 {
            bytes[0] = 1
        }
        image::codecs::jpeg::JpegEncoder::new(&mut bytes)
            .encode_image(&image::RgbImage::new(16, 16))
            .unwrap();
        Ok(bytes)
    }
    fn task_capture(&self, app: &str) -> Result<(Vec<u8>, Vec<Value>), String> {
        let pixels = self.capture(app)?;
        let count = self.captures.load(Ordering::SeqCst);
        if self.case == Case::Switch {
            return Ok((
                pixels,
                vec![
                    json!({"n":7,"role":"AXSwitch","title":"Sync","checked":count>2,
                "_windows":["private-marker"],"x":0,"y":0,"w":2,"h":2,"enabled":true,"clickable":true}),
                ],
            ));
        }
        let rows = if matches!(
            self.case,
            Case::Local
                | Case::NoChecker
                | Case::Contradiction
                | Case::Ax
                | Case::Stale
                | Case::Unchanged
                | Case::Disabled
        ) {
            if matches!(
                self.case,
                Case::Local | Case::NoChecker | Case::Contradiction
            ) && count > 2
            {
                return Ok((
                    pixels,
                    vec![json!({"n":8,"role":"AXStaticText","value":"Saved"})],
                ));
            }
            let title = match self.case {
                Case::Stale if count > 1 => "Send",
                Case::Ax if count > 2 => "ResultFound",
                _ => "SearchControl",
            };
            vec![
                json!({"n":7,"role":"AXButton","title":title,"x":0,"y":0,"w":2,"h":2,"enabled":self.case!=Case::Disabled,"clickable":true}),
            ]
        } else {
            vec![]
        };
        Ok((pixels, rows))
    }
    fn apply(&self, line: &str) -> Result<(), String> {
        assert_eq!(line, "click 1 1");
        self.inputs.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    fn cancel(&self) {}
}

async fn check(case: Case) {
    let home = tempfile::tempdir().unwrap();
    let native = Arc::new(Native {
        case,
        inputs: AtomicUsize::new(0),
        captures: AtomicUsize::new(0),
    });
    let runtime = Runtime::new(home.path().join("agent"), Some(home.path().join("app.db")))
        .with_computer(Arc::new(
            Freefall::new(native.clone()).with_brain(Arc::new(TestBrain(case))),
        ));
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}/v1", server.local_addr().unwrap());
    let (ready, mut waiting) = tokio::sync::mpsc::unbounded_channel();
    let (release, blocked) = mpsc::channel();
    let (paths, offered) = mpsc::channel();
    let model = thread::spawn(move || {
        let mut plans = 0;
        loop {
            let (mut stream, _) = server.accept().unwrap();
            let body = request_body(&stream);
            assert!(!body.to_string().contains("private-marker"));
            if body["tools"].is_array() {
                assert!(!body.to_string().contains("data:image/jpeg"));
                start_sse(&mut stream);
                if plans > 0 {
                    let expected = match case {
                        Case::Success => "modelRequests",
                        Case::Ax => "axClicks",
                        Case::Switch | Case::Local | Case::NoChecker => {
                            assert_eq!(plans, 2);
                            "verification"
                        }
                        Case::Stale => "画面已变化",
                        Case::Disabled => "控件编号已失效",
                        Case::Unchanged => "均无变化",
                        Case::Decline => "用户拒绝",
                        Case::Altered => "与规划不一致",
                        Case::ProcessChanged => "进程已变化",
                        Case::Unverified | Case::Contradiction => "未经确认",
                        _ => panic!("unexpected model continuation"),
                    };
                    assert!(body.to_string().contains(expected), "missing {expected}");
                    send_answer(&mut stream, Protocol::Chat);
                    return;
                }
                let names: Vec<_> = body["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(|tool| tool["function"]["name"].as_str())
                    .filter(|name| name.starts_with("computer_"))
                    .map(str::to_owned)
                    .collect();
                assert!(names.iter().any(|name| name == "computer_run_task"));
                paths.send(names).unwrap();
                send_event(
                    &mut stream,
                    json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"task","type":"function","function":{
                    "name":"computer_run_task","arguments":json!({"app":"FixtureApp","goal":goal(case)}).to_string()}}]},"finish_reason":"tool_calls"}]}),
                );
            } else {
                assert_eq!(body["model"], "fixture");
                assert!(body.to_string().contains("data:image/jpeg"));
                assert!(!body.to_string().contains("MAIN_SECRET"));
                if case == Case::CancelModel {
                    ready.send(()).unwrap();
                    blocked.recv_timeout(Duration::from_secs(5)).unwrap();
                    return;
                }
                start_sse(&mut stream);
                if case == Case::Ax && plans == 2 {
                    assert!(body.to_string().contains("ResultFound"));
                    assert!(!body.to_string().contains("SearchControl"));
                }
                let answer = match plans {
                    0 if case == Case::Local => "click #7\nclick #8",
                    2 if matches!(case, Case::Switch | Case::Local | Case::NoChecker) => {
                        panic!("unexpected verifier")
                    }
                    0 if matches!(
                        case,
                        Case::Local
                            | Case::NoChecker
                            | Case::Contradiction
                            | Case::Ax
                            | Case::Stale
                            | Case::Unchanged
                            | Case::Disabled
                    ) =>
                    {
                        "click #7"
                    }
                    0 => "click 1 1",
                    1 => "done \"ok\"",
                    2 if matches!(case, Case::Unverified | Case::Contradiction) => "UNVERIFIED",
                    2 => "VERIFIED",
                    _ => panic!("extra request"),
                };
                plans += 1;
                send_event(
                    &mut stream,
                    json!({"choices":[{"delta":{"content":answer},"finish_reason":"stop"}]}),
                );
                if case == Case::Stop {
                    return;
                }
            }
            if case == Case::Budget {
                send_goal_text(&mut stream, "", Some(8));
                if plans == 1 {
                    return;
                }
            } else {
                write!(stream, "data: [DONE]\n\n").unwrap();
            }
        }
    });
    let start=dispatch(&runtime,"session/start",json!({"approvalPolicy":"bypass","model":{"model":"fixture","baseUrl":base_url,"capabilities":{"vision":"supported"}}})).response.unwrap();
    let session = &start["result"]["sessionId"];
    let text = if case == Case::Success {
        "Click the field, then type MAIN_SECRET in the desktop app"
    } else {
        "desktop MAIN_SECRET"
    };
    let turn = dispatch(
        &runtime,
        "turn/start",
        json!({"sessionId":session,"text":text,"budget":if case==Case::Budget {json!({"tokens":16})}else{json!({})}}),
    )
    .pending
    .unwrap();
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    let pending = tokio::spawn(turn.run(Arc::new(move |e| {
        let _ = tx.send(e);
    })));
    for (index, detail) in [
        "委托 Freefall",
        "读取「FixtureApp」",
        "click 1 1",
        "读取「FixtureApp」",
    ]
    .iter()
    .enumerate()
    {
        if (index == 2 && matches!(case, Case::Altered | Case::Disabled | Case::Budget))
            || (index == 3 && case == Case::Stale)
        {
            break;
        }
        if index == 2 && case == Case::CancelModel {
            tokio::time::timeout(Duration::from_secs(5), waiting.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(runtime.control_computer("stop").unwrap().len(), 1);
            break;
        }
        let request = wait_event(&mut events, "approval/request").await;
        assert!(
            request["params"]["detail"]
                .as_str()
                .unwrap()
                .contains(detail)
        );
        assert_eq!(
            native.inputs.load(Ordering::SeqCst),
            usize::from(index == 3)
        );
        if index == 2 && case == Case::Stop {
            assert_eq!(runtime.control_computer("pause").unwrap().len(), 1);
            break;
        }
        let approved = !(case == Case::Decline && index == 2);
        dispatch(
            &runtime,
            "approval/respond",
            json!({"id":request["id"],"approved":approved}),
        );
        if !approved {
            break;
        }
    }
    tokio::time::timeout(Duration::from_secs(5), pending)
        .await
        .unwrap()
        .unwrap();
    if case == Case::CancelModel {
        release.send(()).unwrap()
    }
    if case == Case::Budget {
        let done = wait_event(&mut events, "turn/completed").await;
        assert!(
            done["params"]["error"]
                .as_str()
                .unwrap()
                .contains("Token 预算"),
            "{done}"
        );
        assert_eq!(done["params"]["usage"]["totalTokens"], 16);
    }
    model.join().unwrap();
    let names = offered.recv().unwrap();
    assert!(
        names.iter().any(|name| name == "computer_observe")
            && names.iter().any(|name| name == "computer_act"),
        "{names:?}"
    );
    assert_eq!(
        native.inputs.load(Ordering::SeqCst),
        usize::from(matches!(
            case,
            Case::Success
                | Case::Unverified
                | Case::ProcessChanged
                | Case::Local
                | Case::Switch
                | Case::NoChecker
                | Case::Contradiction
                | Case::Ax
                | Case::Unchanged
        ))
    );
}

#[tokio::test]
async fn freefall_task_checks_every_step_and_verifies_result() {
    check(Case::Success).await;
}

#[tokio::test]
async fn freefall_rejects_unverified_completion() {
    check(Case::Unverified).await;
}
#[tokio::test]
async fn freefall_task_decline_pause_and_inflight_stop_prevent_input() {
    for case in [Case::Decline, Case::Stop, Case::CancelModel] {
        check(case).await
    }
}
#[tokio::test]
async fn freefall_task_rejects_modified_action_and_replaced_target() {
    check(Case::Altered).await;
    check(Case::ProcessChanged).await;
}

#[tokio::test]
async fn freefall_ax_click_and_verify_changed_control_with_identical_pixels() {
    check(Case::Ax).await;
}

#[tokio::test]
async fn freefall_ax_rejects_disabled_or_replaced_control_and_stops_without_progress() {
    for case in [Case::Disabled, Case::Stale, Case::Unchanged] {
        check(case).await;
    }
}

#[tokio::test]
async fn freefall_local_ax_verification_drops_queued_actions_and_skips_verifier() {
    check(Case::Local).await;
    check(Case::Switch).await;
    check(Case::NoChecker).await;
    check(Case::Contradiction).await;
}

#[tokio::test]
async fn freefall_planning_exhausts_budget_before_native_input() {
    check(Case::Budget).await;
}
