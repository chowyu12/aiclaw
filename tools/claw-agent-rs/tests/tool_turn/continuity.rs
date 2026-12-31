use super::*;

// Wake a blocked accept when a guard ends the turn before the fixture's cap.
async fn replay(
    runtime: &Runtime,
    workdir: &std::path::Path,
    window: u64,
    respond: impl FnMut(usize, &Value, &mut TcpStream) + Send + 'static,
) -> (String, Value, usize) {
    replay_text(
        runtime,
        workdir,
        window,
        "Check retained observations",
        respond,
    )
    .await
}

async fn replay_text(
    runtime: &Runtime,
    workdir: &std::path::Path,
    window: u64,
    text: &str,
    mut respond: impl FnMut(usize, &Value, &mut TcpStream) + Send + 'static,
) -> (String, Value, usize) {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = server.local_addr().unwrap();
    let started = dispatch(
        runtime,
        "session/start",
        json!({
            "workdir":workdir, "model":{"model":"fixture","baseUrl":format!("http://{addr}/v1"),
            "apiProtocol":"chat-completions","contextWindow":window}
        }),
    )
    .response
    .unwrap();
    let session = started["result"]["sessionId"].as_str().unwrap().to_owned();
    let (stop, done) = mpsc::channel();
    let fixture = thread::spawn(move || {
        for n in 0..30 {
            let (mut stream, _) = server.accept().unwrap();
            if done.try_recv().is_ok() {
                return n;
            }
            let request = request_body(&stream);
            respond(n, &request, &mut stream);
        }
        panic!("unexpected loop");
    });
    let result = run_custom_turn(runtime, json!({"sessionId":session,"text":text})).await;
    stop.send(()).unwrap();
    TcpStream::connect(addr).unwrap();
    (session, result, fixture.join().unwrap())
}

#[tokio::test]
async fn repeated_description_only_counts_actual_catalog_changes() {
    let mut outcomes = vec![];
    for host in ["desktop", "mobile", "cli"] {
        let home = tempfile::tempdir().unwrap();
        let work = home.path().join("work");
        std::fs::create_dir(&work).unwrap();
        let runtime = Runtime::new(home.path().join("agent"), None);
        let runtime = match host {
            "desktop" => runtime.with_desktop_configuration(),
            "mobile" => runtime.with_mobile_services(),
            _ => runtime
                .with_run_options(Default::default())
                .with_cli_mcp_config(home.path().join("config.json"))
                .with_user_input(),
        };
        runtime.set_desktop_policy("bypass").unwrap();
        let (_, result, count) = replay(&runtime, &work, 0, |n, body, s| {
            if n > 0 {
                assert!(body["messages"].to_string().contains("loaded"));
            }
            start_sse(s);
            if n == 6 {
                send_goal_text(s, "unexpected", Some(8))
            } else {
                send_goal_call(s, "tool_describe", json!({"name":"write_file"}));
            }
        })
        .await;
        eprintln!(
            "DESCRIBE {host} requests={count} usage={}",
            result["params"]["usage"]
        );
        outcomes.push((count, result));
    }
    for (count, result) in outcomes {
        assert_eq!(count, 4);
        assert!(
            result["params"]["error"]
                .as_str()
                .unwrap()
                .contains("连续 4 轮")
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn large_command_stops_and_fork_keeps_only_selected_outputs() {
    let home = tempfile::tempdir().unwrap();
    let work = home.path().join("work");
    std::fs::create_dir(&work).unwrap();
    std::fs::write(work.join("note.txt"), "abcdefghij".repeat(2100)).unwrap();
    let runtime = Runtime::new(home.path().join("agent"), None).with_desktop_configuration();
    runtime.set_desktop_policy("bypass").unwrap();
    let (session, result, count) = replay(&runtime, &work, 0, |n, body, s| {
        if n > 0 {
            assert!(body["messages"].to_string().contains("output_id="));
        }
        start_sse(s);
        if n == 6 {
            send_goal_text(s, "unexpected", Some(8))
        } else {
            send_goal_call(s, "run_command", json!({"command":"cat note.txt"}));
        }
    })
    .await;
    let rpc =
        |method, params| dispatch(&runtime, method, params).response.unwrap()["result"].clone();
    let db = rusqlite::Connection::open(home.path().join("agent/sessions.db")).unwrap();
    let messages: String = db
        .query_row(
            "SELECT messages FROM sessions WHERE id=?",
            [&session],
            |r| r.get(0),
        )
        .unwrap();
    let messages: Vec<Value> = serde_json::from_str(&messages).unwrap();
    let boundary = &messages.iter().find(|m| m["Role"] == "assistant").unwrap()["ID"];
    let fork = rpc(
        "session/fork",
        json!({"sessionId":session,"itemId":boundary}),
    );
    let full = rpc("session/fork", json!({"sessionId":session}));
    rpc("session/delete", json!({"sessionId":session}));
    let bodies = |id: &Value| {
        db.query_row(
            "SELECT count(*) FROM work_state w JOIN tool_output_objects o
            ON o.digest=json_extract(w.body,'$.object') WHERE w.session_id=?
            AND w.kind LIKE 'tool-output:%' AND length(json_extract(o.body,'$.text'))>=21000",
            [id.as_str().unwrap()],
            |r| r.get::<_, usize>(0),
        )
        .unwrap()
    };
    let prefix = bodies(&fork["sessionId"]);
    let all = bodies(&full["sessionId"]);
    eprintln!(
        "LARGE requests={count} usage={} prefix={prefix} full={all}",
        result["params"]["usage"]
    );
    assert_eq!((count, prefix, all), (4, 1, 4));
    let objects = || {
        db.query_row("SELECT count(*) FROM tool_output_objects", [], |r| {
            r.get::<_, usize>(0)
        })
        .unwrap()
    };
    assert_eq!(objects(), 1);
    rpc("session/delete", json!({"sessionId":full["sessionId"]}));
    assert_eq!(objects(), 1);
    rpc("session/delete", json!({"sessionId":fork["sessionId"]}));
    assert_eq!(objects(), 0);
    assert!(
        result["params"]["error"]
            .as_str()
            .unwrap()
            .contains("连续 4 轮")
    );
}

#[tokio::test]
async fn proactive_compactions_continue_after_two_in_one_turn() {
    four_compactions(false).await;
}

#[tokio::test]
async fn reactive_compactions_continue_after_two_in_one_turn() {
    four_compactions(true).await;
}

async fn four_compactions(reactive: bool) {
    let home = tempfile::tempdir().unwrap();
    let work = home.path().join("work");
    std::fs::create_dir(&work).unwrap();
    std::fs::write(work.join("note.txt"), "abcdefghij".repeat(1600)).unwrap();
    let runtime = Runtime::new(home.path().join("agent"), None);
    runtime.set_desktop_policy("bypass").unwrap();
    let mut calls = 0;
    let mut summaries = 0;
    let window = if reactive { 0 } else { 4000 };
    let (id, result, count) = replay(&runtime, &work, window, move |_, body, s| {
        if !body["tools"].is_array() {
            summaries += 1;
            context_reply(s, &format!("saved checkpoint {summaries}"), 100);
        } else if calls > summaries {
            let error = concat!(
                r#"{"error":{"code":"context_length_exceeded","#,
                r#""message":"maximum context length"}}"#
            );
            return_http(s, "400 Bad Request", "application/json", &[], error);
        } else if calls == 4 {
            assert!(body["messages"].to_string().contains("saved checkpoint 4"));
            context_reply(s, "finished", 100);
        } else {
            calls += 1;
            start_sse(s);
            send_goal_call(s, "read_file", json!({"path":"note.txt","limit":calls}));
        }
    })
    .await;
    let status = dispatch(&runtime, "session/context", json!({"sessionId":id}))
        .response
        .unwrap();
    eprintln!(
        "LONG reactive={reactive} requests={count} compactions={} error={}",
        status["result"]["compactions"], result["params"]["error"]
    );
    assert!(result["params"]["error"].is_null(), "{result}");
    assert_eq!(status["result"]["compactions"], 4);
    assert_eq!(count, if reactive { 13 } else { 9 });
}

#[tokio::test]
async fn child_sample_consumes_the_same_turn_budget() {
    let home = tempfile::tempdir().unwrap();
    let runtime = Runtime::new(home.path().join("agent"), None).with_desktop_configuration();
    runtime.set_desktop_policy("bypass").unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, done) = mpsc::channel();
    let fixture = thread::spawn(move || {
        let mut child_seen = false;
        for n in 0..4 {
            let (mut stream, _) = listener.accept().unwrap();
            if done.try_recv().is_ok() {
                assert!(child_seen);
                return n;
            }
            let body = request_body(&stream);
            let last = body["messages"].as_array().unwrap().last().unwrap();
            start_sse(&mut stream);
            if n == 0 {
                send_goal_call(
                    &mut stream,
                    "spawn_agent",
                    json!({"task_name":"research","message":"check observation","fork_turns":"none"}),
                );
            } else if n == 3 {
                send_goal_text(&mut stream, "unexpected fourth sample", Some(8));
            } else if last["role"] == "tool" {
                send_goal_call(&mut stream, "wait_agent", json!({}));
            } else {
                assert!(!child_seen);
                child_seen = true;
                send_goal_text(&mut stream, "verified", Some(8));
            }
        }
        4
    });
    let session = dispatch(
        &runtime,
        "session/start",
        json!({"workdir":home.path(),"model":{
            "model":"fixture","baseUrl":format!("http://{addr}/v1"),"apiProtocol":"chat-completions"
        }}),
    )
    .response
    .unwrap()["result"]["sessionId"]
        .clone();
    let pending = dispatch(
        &runtime,
        "turn/start",
        json!({"sessionId":session,"text":"delegate","budget":{"tokens":24}}),
    );
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::time::timeout(
        Duration::from_secs(8),
        pending.pending.unwrap().run(Arc::new(move |event| {
            if event["params"]["sessionId"] == session {
                let _ = tx.send(event);
            }
        })),
    )
    .await
    .unwrap();
    let result = wait_event(&mut rx, "turn/completed").await;
    let _ = stop.send(());
    let _ = TcpStream::connect(addr);
    let samples = fixture.join().unwrap();
    eprintln!(
        "SHARED samples={samples} parent={} error={}",
        result["params"]["usage"], result["params"]["error"]
    );
    assert_eq!(samples, 3);
    assert!(
        result["params"]["error"]
            .as_str()
            .is_some_and(|e| e.contains("Token 预算已用尽")),
        "{result}"
    );
    assert_eq!(result["params"]["usage"]["totalTokens"], 16);
}

#[tokio::test]
async fn unsupported_commands_are_hidden_and_rejected_even_when_requested_directly() {
    for mobile in [true, false] {
        let home = tempfile::tempdir().unwrap();
        let work = home.path().join("work");
        std::fs::create_dir(&work).unwrap();
        let runtime = Runtime::new(home.path().join("agent"), None);
        let runtime = if mobile {
            runtime.with_mobile_services()
        } else {
            runtime
                .with_run_options(Default::default())
                .with_user_input()
        };
        runtime.set_desktop_policy("bypass").unwrap();
        let (_, result, count) = replay(&runtime, &work, 0, |n, request, stream| {
            assert!(
                !request["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|t| t["function"]["name"] == "run_command")
            );
            start_sse(stream);
            if n == 0 {
                send_goal_call(stream, "run_command", json!({"command":"echo fixture"}));
            } else {
                assert!(
                    request["messages"]
                        .to_string()
                        .contains("当前客户端未启用此工具")
                );
                send_goal_text(stream, "unsupported", Some(8));
            }
        })
        .await;
        assert_eq!(count, 2);
        assert!(result["params"]["error"].is_null(), "{result}");
    }
}

#[tokio::test]
async fn rejected_handoff_is_not_generated_twice_for_the_same_context() {
    let home = tempfile::tempdir().unwrap();
    let work = home.path().join("work");
    std::fs::create_dir(&work).unwrap();
    std::fs::write(work.join("note.txt"), "x".repeat(16000)).unwrap();
    let runtime = Runtime::new(home.path().join("agent"), None);
    runtime.set_desktop_policy("bypass").unwrap();
    let (id, result, count) = replay(&runtime, &work, 4000, |n, body, s| {
        if n == 0 {
            start_sse(s);
            send_goal_call(s, "read_file", json!({"path":"note.txt"}));
        } else if !body["tools"].is_array() {
            context_reply(s, &"y".repeat(24000), 100);
        } else {
            let error = r#"{"error":{"code":"context_length_exceeded","message":"maximum context length"}}"#;
            return_http(s, "400 Bad Request", "application/json", &[], error);
        }
    }).await;
    eprintln!(
        "REJECT requests={count} usage={} error={}",
        result["params"]["usage"], result["params"]["error"]
    );
    assert!(
        result["params"]["error"]
            .as_str()
            .unwrap()
            .contains("上下文")
    );
    let status = dispatch(&runtime, "session/context", json!({"sessionId":id}))
        .response
        .unwrap();
    assert_eq!(status["result"]["compactions"], 0);
    let db = rusqlite::Connection::open(home.path().join("agent/sessions.db")).unwrap();
    let saved: String = db
        .query_row("SELECT messages FROM sessions WHERE id=?", [id], |r| {
            r.get(0)
        })
        .unwrap();
    assert!(saved.contains(&"x".repeat(1000)) && !saved.contains(&"y".repeat(1000)));
    assert_eq!(count, 3);
    assert_eq!(result["params"]["usage"]["totalTokens"], 120);
}

#[tokio::test]
async fn fresh_tool_output_allows_a_new_summary_after_rejection() {
    let home = tempfile::tempdir().unwrap();
    let work = home.path().join("work");
    std::fs::create_dir(&work).unwrap();
    for name in ["a.txt", "b.txt"] {
        std::fs::write(work.join(name), name.repeat(3200)).unwrap();
    }
    let runtime = Runtime::new(home.path().join("agent"), None);
    runtime.set_desktop_policy("bypass").unwrap();
    let (_, result, count) = replay(&runtime, &work, 4000, |n, body, s| match n {
        0 | 2 => {
            start_sse(s);
            let path = if n == 0 { "a.txt" } else { "b.txt" };
            send_goal_call(s, "read_file", json!({"path":path}));
        }
        1 => context_reply(s, &"y".repeat(24000), 100),
        3 => {
            assert!(!body["tools"].is_array());
            assert!(body["messages"].to_string().contains("b.txtb.txt"));
            context_reply(s, "fresh summary", 100);
        }
        _ => {
            assert!(body["messages"].to_string().contains("fresh summary"));
            context_reply(s, "finished", 100);
        }
    })
    .await;
    assert!(result["params"]["error"].is_null(), "{result}");
    assert_eq!(count, 5);
}

#[tokio::test]
async fn optional_tools_use_explicit_signals_and_remain_discoverable_on_all_hosts() {
    let mut misses = Vec::new();
    for host in ["desktop", "mobile", "cli"] {
        let home = tempfile::tempdir().unwrap();
        let work = home.path().join("work");
        std::fs::create_dir(&work).unwrap();
        let runtime = Runtime::new(home.path().join("agent"), None);
        let runtime = match host {
            "desktop" => runtime.with_desktop_configuration(),
            "mobile" => runtime.with_mobile_services(),
            _ => runtime
                .with_run_options(Default::default())
                .with_cli_mcp_config(home.path().join("config.json"))
                .with_user_input(),
        };
        runtime.set_desktop_policy("bypass").unwrap();
        for (case, text) in [
            (
                "ordinary",
                "Explain password validation in a user-agent header.",
            ),
            ("explicit", "生成 report.docx"),
            ("discover", "Prepare a printable report"),
        ] {
            let (tx, rx) = mpsc::channel();
            let (_, result, count) = replay_text(&runtime, &work, 0, text, move |n, body, s| {
                let tools = body["tools"].as_array().unwrap();
                let has = |name| tools.iter().any(|t| t["function"]["name"] == name);
                tx.send((
                    tools.len(),
                    body["tools"].to_string().len(),
                    has("write_docx"),
                    has("spawn_agent"),
                    has("computer_run_task"),
                ))
                .unwrap();
                start_sse(s);
                if case == "discover" && n == 0 {
                    send_goal_call(s, "tool_describe", json!({"name":"write_docx"}));
                } else {
                    send_goal_text(s, "ok", Some(8));
                }
            })
            .await;
            assert!(result["params"]["error"].is_null(), "{result}");
            let samples = rx.into_iter().collect::<Vec<_>>();
            eprintln!("ROUTING {host} {case} {samples:?} requests={count}");
            assert_eq!(count, if case == "discover" { 2 } else { 1 });
            if samples[0].2 != (case == "explicit")
                || samples[0].3
                || samples.iter().any(|s| s.4)
                || (case == "discover" && !samples[1].2)
            {
                misses.push((host, case));
            }
        }
    }
    assert!(misses.is_empty(), "{misses:?}");
}

#[tokio::test]
async fn mixed_batch_keeps_order_ids_and_charges_each_sample_once() {
    let home = tempfile::tempdir().unwrap();
    let work = home.path().join("work");
    std::fs::create_dir(&work).unwrap();
    std::fs::write(work.join("note.txt"), "visible-result").unwrap();
    let runtime = Runtime::new(home.path().join("agent"), None);
    runtime.set_desktop_policy("bypass").unwrap();
    let (id, result, count) = replay(&runtime, &work, 0, |n, body, stream| {
        start_sse(stream);
        if n == 0 {
            let calls = ["missing.txt", "note.txt"]
                .iter()
                .enumerate()
                .map(|(index, path)| {
                    json!({"index":index,"id":format!("batch-{index}"),"type":"function",
                    "function":{"name":"read_file","arguments":json!({"path":path}).to_string()}})
                })
                .collect::<Vec<_>>();
            send_event(
                stream,
                json!({"choices":[{"delta":{"tool_calls":calls},"finish_reason":"tool_calls"}]}),
            );
            send_goal_text(stream, "", Some(8));
        } else {
            let replies = body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|m| m["role"] == "tool")
                .collect::<Vec<_>>();
            assert_eq!(replies.len(), 2);
            assert_eq!(replies[0]["tool_call_id"], "batch-0");
            assert_eq!(replies[1]["tool_call_id"], "batch-1");
            assert!(replies[1]["content"].to_string().contains("visible-result"));
            send_goal_text(stream, "finished", Some(8));
        }
    })
    .await;
    assert_eq!(count, 2);
    assert!(result["params"]["error"].is_null(), "{result}");
    assert_eq!(result["params"]["usage"]["totalTokens"], 16);
    let db = rusqlite::Connection::open(home.path().join("agent/sessions.db")).unwrap();
    let saved: String = db
        .query_row("SELECT messages FROM sessions WHERE id=?", [id], |r| {
            r.get(0)
        })
        .unwrap();
    let messages: Vec<Value> = serde_json::from_str(&saved).unwrap();
    let replies = messages
        .iter()
        .filter(|m| m["Role"] == "tool")
        .collect::<Vec<_>>();
    assert_eq!(replies.len(), 2);
    assert_eq!(replies[0]["ToolCallID"], "batch-0");
    assert_eq!(replies[1]["ToolCallID"], "batch-1");
    assert_eq!(replies[0]["sampling"]["toolFailed"], true);
    assert_eq!(replies[1]["sampling"]["toolFailed"], false);
}
