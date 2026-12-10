use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};

use serde_json::{Value, json};

const PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jR2kAAAAASUVORK5CYII=";

fn rpc(mut input: impl Write, id: u64, method: &str, params: Value) {
    writeln!(
        input,
        "{}",
        json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
    )
    .unwrap();
    input.flush().unwrap();
}

#[test]
fn text_turn_streams_persists_and_deduplicates_submissions() {
    run_turns(false, "chat-completions");
}

#[test]
fn encrypted_provider_uses_latest_saved_endpoint_without_exposing_key() {
    run_turns(true, "chat-completions");
}

#[test]
fn responses_image_turn_streams_and_can_be_interrupted() {
    run_turns(false, "responses");
}

#[test]
fn anthropic_image_turn_streams_and_can_be_interrupted() {
    run_turns(false, "anthropic-messages");
}

#[test]
fn gemini_image_turn_streams_and_can_be_interrupted() {
    run_turns(false, "gemini");
}

fn run_turns(saved_provider: bool, protocol: &'static str) {
    let responses = protocol == "responses";
    let anthropic = protocol == "anthropic-messages";
    let gemini = protocol == "gemini";
    let native = anthropic || gemini;
    let with_image = saved_provider || protocol != "chat-completions";
    let user_text = if native { "" } else { "你好" };
    let store = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let app_db = store.path().join("aiclaw.db");
    let provider_db = if saved_provider {
        let db = rusqlite::Connection::open(&app_db).unwrap();
        db.execute_batch("CREATE TABLE providers (id INTEGER PRIMARY KEY,name TEXT,type TEXT,base_url TEXT,
            api_key TEXT,enabled INTEGER,api_protocol TEXT,routing_mode TEXT,model_overrides TEXT,models TEXT);").unwrap();
        // AES-256-GCM fixture generated with Go crypto/cipher using a fixed test nonce.
        let ciphertext = "enc:v1:RUVFRUVFRUVFRUVFm8z6yJyVT7TLZA6zhVJP0ePIpeFQgzhaJSP3R6072ep8KBA=";
        db.execute("INSERT INTO providers VALUES (1,'fixture','openai-compatible',?1,?2,1,'responses','manual',?3,?4)",
            [&base_url, ciphertext, r#"{"test":"chat-completions"}"#, r#"["test#vision"]"#]).unwrap();
        std::fs::write(store.path().join("secret.key"), "2a".repeat(32)).unwrap();
        Some(db)
    } else {
        None
    };
    let (seen_tx, seen_rx) = mpsc::channel();
    let fixture = thread::spawn(move || {
        for attempt in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(4)))
                .unwrap();
            let mut reader = BufReader::new(&stream);
            let mut request_line = String::new();
            reader.read_line(&mut request_line).unwrap();
            let expected_path = match (protocol, saved_provider, attempt) {
                ("responses", _, _) => "/v1/responses",
                ("anthropic-messages", _, _) => "/v1/messages",
                ("gemini", _, 0) => "/v1/models/test:streamGenerateContent?alt=sse",
                ("gemini", _, _) => "/v1/models/replacement:streamGenerateContent?alt=sse",
                (_, true, 1) => "/v1/new/chat/completions",
                _ => "/v1/chat/completions",
            };
            assert!(
                request_line.starts_with(&format!("POST {expected_path} ")),
                "{request_line}"
            );
            let mut size = 0;
            let mut authorization = String::new();
            let mut native_key = String::new();
            let mut anthropic_version = String::new();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
                if let Some((name, value)) = line.split_once(':')
                    && name.eq_ignore_ascii_case("authorization")
                {
                    authorization = value.trim().to_owned();
                }
                if let Some((name, value)) = line.split_once(':') {
                    if anthropic && name.eq_ignore_ascii_case("x-api-key")
                        || gemini && name.eq_ignore_ascii_case("x-goog-api-key")
                    {
                        native_key = value.trim().into();
                    }
                    if name.eq_ignore_ascii_case("anthropic-version") {
                        anthropic_version = value.trim().into();
                    }
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    size = value.trim().parse().unwrap();
                }
            }
            assert_eq!(
                authorization,
                if saved_provider {
                    "Bearer fixture-key-from-go"
                } else {
                    ""
                }
            );
            if native {
                assert_eq!(native_key, "native-fixture-key");
            }
            if anthropic {
                assert_eq!(anthropic_version, "2023-06-01");
            }
            let mut body = vec![0; size];
            reader.read_exact(&mut body).unwrap();
            seen_tx
                .send(serde_json::from_slice::<Value>(&body).unwrap())
                .unwrap();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            if native {
                let text = if attempt == 0 { "你好" } else { "部分" };
                let mut events = if anthropic {
                    vec![
                        json!({"type":"message_start"}),
                        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}),
                    ]
                } else {
                    vec![json!({"candidates":[{"index":0,"content":{"parts":[
                        {"thought":true,"text":"hidden native thought"},{"text":text}
                    ]}}]})]
                };
                if attempt == 0 {
                    if anthropic {
                        events.extend([
                            json!({"type":"content_block_stop","index":0}),
                            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"}}),
                            json!({"type":"message_stop"}),
                        ]);
                    } else {
                        events.push(json!({"candidates":[{"index":0,"finishReason":"STOP"}]}));
                    }
                }
                for event in events {
                    write!(stream, "data: {event}\n\n").unwrap();
                }
                stream.flush().unwrap();
                if attempt == 1 {
                    assert_eq!(stream.read(&mut [0; 1]).unwrap(), 0);
                }
                continue;
            }
            if responses {
                let text = if attempt == 0 { "你好" } else { "部分" };
                let delta = json!({"type":"response.output_text.delta","delta":text});
                write!(
                    stream,
                    "event: response.output_text.delta\r\ndata: {delta}\r\n\r\n"
                )
                .unwrap();
                stream.flush().unwrap();
                if attempt == 0 {
                    let final_event = json!({"type":"response.completed","response":{"status":"completed",
                        "output":[{"type":"message","status":"completed","content":[{"type":"output_text","text":text}]}]}});
                    write!(stream, "data: {final_event}\n\n").unwrap();
                } else {
                    let mut end = [0; 1];
                    assert_eq!(stream.read(&mut end).unwrap(), 0);
                }
                continue;
            }
            if attempt == 0 {
                write!(
                    stream,
                    "data: {{\"choices\":[{{\"delta\":{{\"content\":\"你\"}}}}]}}\r\n\r\n"
                )
                .unwrap();
                stream.flush().unwrap();
                write!(stream, "data: {{\"choices\":[{{\"delta\":{{\"content\":\"好\"}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n").unwrap();
            } else {
                write!(
                    stream,
                    "data: {{\"choices\":[{{\"delta\":{{\"content\":\"部分\"}}}}]}}\n\n"
                )
                .unwrap();
                stream.flush().unwrap();
                // Cancellation drops the HTTP stream while the fixture is still sending.
                let mut end = [0; 1];
                assert_eq!(stream.read(&mut end).unwrap(), 0);
            }
        }
    });

    let mut command = Command::new(env!("CARGO_BIN_EXE_aiclaw-app-server"));
    command.env_remove("AICLAW_LLM_KEY");
    if native {
        command.env("AICLAW_LLM_KEY", "native-fixture-key");
    }
    let mut child = command
        .arg("serve")
        .arg(format!("--data-home={}", store.path().display()))
        .arg(format!("--app-db={}", app_db.display()))
        .env_remove("AICLAW_MASTER_KEY")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let output = child.stdout.take().unwrap();
    let (events_tx, events_rx) = mpsc::channel();
    let stdout_reader = thread::spawn(move || {
        for line in BufReader::new(output).lines().map_while(Result::ok) {
            assert!(!line.contains("fixture-key-from-go"));
            assert!(!line.contains("enc:v1:"));
            if events_tx
                .send(serde_json::from_str::<Value>(&line).unwrap())
                .is_err()
            {
                break;
            }
        }
    });
    let next = || {
        events_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("server event")
    };
    let until = |select: &dyn Fn(&Value) -> bool| loop {
        let frame = next();
        if select(&frame) {
            break frame;
        }
    };

    if saved_provider {
        rpc(&mut input, 11, "provider/list", json!({}));
        let list = next();
        let provider = &list["result"]["providers"][0];
        assert_eq!(provider["apiKeySet"], true);
        assert_eq!(provider["modelRoutes"]["test"]["source"], "model-override");
        assert_eq!(
            provider["modelRoutes"]["test"]["apiProtocol"],
            "chat-completions"
        );
        assert_eq!(
            provider["modelRoutes"]["test"]["capabilities"]["vision"],
            "supported"
        );
    }
    let model = if saved_provider {
        json!({"providerId":1,"model":"test","baseUrl":"https://unused.invalid/v1","apiProtocol":"responses"})
    } else {
        json!({"model":"test","baseUrl":base_url,"apiProtocol":protocol})
    };
    rpc(&mut input, 1, "session/start", json!({"model":model}));
    let start = next();
    let session = start["result"]["sessionId"].as_str().unwrap();
    let mut message = json!({"sessionId": session,"requestId":"first","text":user_text,"timeZone":"Asia/Kathmandu"});
    if gemini {
        message.as_object_mut().unwrap().remove("text");
    }
    if with_image {
        let mut invalid = message.clone();
        invalid["images"] = json!(["not an image"]);
        rpc(&mut input, 20, "turn/start", invalid);
        assert_eq!(next()["error"]["code"], -32602);
        message["images"] = json!([PNG]);
    }
    rpc(&mut input, 2, "turn/start", message.clone());
    let ack = next();
    let turn = ack["result"]["turnId"].as_str().unwrap();
    assert_eq!(next()["method"], "turn/started");
    let body = seen_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let messages = if responses { "input" } else { "messages" };
    let user_parts = |body: &Value| {
        if anthropic {
            body["messages"][0]["content"].clone()
        } else if gemini {
            body["contents"][0]["parts"].clone()
        } else {
            body[messages][1]["content"].clone()
        }
    };
    let assert_image = |parts: &Value| {
        let data_url = format!("data:image/png;base64,{PNG}");
        let expected = match protocol {
            "anthropic-messages" => {
                json!({"type":"image","source":{"type":"base64","media_type":"image/png","data":PNG}})
            }
            "gemini" => json!({"inlineData":{"mimeType":"image/png","data":PNG}}),
            "responses" => json!({"type":"input_image","image_url":data_url}),
            _ => json!({"type":"image_url","image_url":{"url":data_url}}),
        };
        assert_eq!(parts[1], expected);
    };
    let parts = user_parts(&body);
    if with_image {
        assert_image(&parts);
    }
    if responses {
        assert_eq!(body["store"], false);
    }
    let text = if anthropic {
        assert!(
            body["system"][0]["text"]
                .as_str()
                .unwrap()
                .contains("Current local time")
        );
        body["messages"][0]["content"][0]["text"].as_str()
    } else if gemini {
        assert!(
            body["systemInstruction"]["parts"][0]["text"]
                .as_str()
                .unwrap()
                .contains("Current local time")
        );
        body["contents"][0]["parts"][0]["text"].as_str()
    } else {
        if with_image {
            parts[0]["text"].as_str()
        } else {
            parts.as_str()
        }
    };
    assert!(text.unwrap().contains("UTC+05:45"));
    if user_text.is_empty() {
        assert!(text.unwrap().contains("1 image(s) with no text"));
    }
    let mut reply = String::new();
    let mut user_completed = false;
    let complete = loop {
        let event = next();
        match event["method"].as_str() {
            Some("item/delta") => reply.push_str(event["params"]["delta"].as_str().unwrap()),
            Some("item/completed") if event["params"]["item"]["kind"] == "userMessage" => {
                let item = &event["params"]["item"];
                assert_eq!(item["text"], user_text);
                if with_image {
                    assert_eq!(item["images"], json!([PNG]));
                }
                user_completed = true;
            }
            Some("turn/completed") => break event,
            _ => {}
        }
    };
    assert_eq!(reply, "你好");
    assert!(user_completed);
    assert!(complete["params"]["error"].is_null());

    rpc(&mut input, 3, "turn/start", message);
    assert_eq!(next()["result"]["turnId"], turn);
    if with_image {
        rpc(
            &mut input,
            21,
            "turn/start",
            json!({"sessionId":session,"requestId":"first","text":user_text,"images":["changed"]}),
        );
        assert!(
            until(&|event| event["id"] == 21)["error"]["message"]
                .as_str()
                .unwrap()
                .contains("requestId already used")
        );
    }
    rpc(
        &mut input,
        4,
        "session/history",
        json!({"sessionId":session}),
    );
    let history = next();
    if user_text.is_empty() {
        assert!(history["result"]["items"][0]["text"].is_null());
    } else {
        assert_eq!(history["result"]["items"][0]["text"], user_text);
    }
    if with_image {
        assert_eq!(history["result"]["items"][0]["images"], json!([PNG]));
    }
    assert_eq!(history["result"]["items"][2]["text"], "你好");

    if let Some(db) = &provider_db {
        db.execute(
            "UPDATE providers SET base_url=? WHERE id=1",
            [format!("{base_url}/new")],
        )
        .unwrap();
    }
    if !saved_provider {
        rpc(
            &mut input,
            13,
            "session/configure",
            json!({"sessionId":session,"model":{"model":"replacement"}}),
        );
        assert_eq!(next()["result"]["model"]["model"], "replacement");
        rpc(
            &mut input,
            14,
            "session/configure",
            json!({"sessionId":session,"reasoningEffort":"low"}),
        );
        assert_eq!(next()["result"]["model"]["reasoningEffort"], "low");
    }
    rpc(
        &mut input,
        5,
        "turn/start",
        json!({"sessionId":session,"requestId":"second","text":"继续"}),
    );
    let ack = next();
    let turn = ack["result"]["turnId"].as_str().unwrap();
    let body = seen_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    if with_image {
        assert_image(&user_parts(&body));
    }
    if !saved_provider {
        if !gemini {
            assert_eq!(body["model"], "replacement");
        }
        let effort = match protocol {
            "responses" => &body["reasoning"]["effort"],
            "anthropic-messages" => &body["output_config"]["effort"],
            "gemini" => &body["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            _ => &body["reasoning_effort"],
        };
        assert_eq!(effort, if gemini { "LOW" } else { "low" });
    }
    let old_reply = if anthropic {
        &body["messages"][1]["content"][0]["text"]
    } else if gemini {
        assert_eq!(body["contents"][1]["role"], "model");
        &body["contents"][1]["parts"][0]["text"]
    } else {
        &body[messages][2]["content"]
    };
    assert_eq!(old_reply, "你好");
    assert_eq!(
        until(&|e| e["method"] == "item/delta")["params"]["delta"],
        "部分"
    );
    rpc(
        &mut input,
        10,
        "session/resume",
        json!({"sessionId":session}),
    );
    assert_eq!(until(&|e| e["id"] == 10)["result"]["turnId"], turn);
    rpc(
        &mut input,
        6,
        "turn/interrupt",
        json!({"sessionId":session,"turnId":"previous"}),
    );
    assert_eq!(until(&|e| e["id"] == 6)["result"]["interrupted"], false);
    rpc(
        &mut input,
        7,
        "turn/interrupt",
        json!({"sessionId":session,"turnId":turn}),
    );
    let mut stopped = false;
    let mut finished = false;
    while !stopped || !finished {
        let frame = next();
        if frame["id"] == 7 {
            assert_eq!(frame["result"]["interrupted"], true);
            stopped = true;
        }
        if frame["method"] == "turn/completed" {
            assert_eq!(frame["params"]["error"], "已中断");
            finished = true;
        }
    }
    rpc(
        &mut input,
        8,
        "session/history",
        json!({"sessionId":session}),
    );
    let history = until(&|event| event["id"] == 8);
    assert_eq!(history["result"]["items"][5]["text"], "部分");
    if let Some(db) = &provider_db {
        db.execute("UPDATE providers SET enabled=0 WHERE id=1", [])
            .unwrap();
        rpc(
            &mut input,
            12,
            "turn/start",
            json!({"sessionId":session,"requestId":"disabled","text":"continue"}),
        );
        assert!(
            until(&|event| event["id"] == 12)["error"]["message"]
                .as_str()
                .unwrap()
                .contains("已停用")
        );
        let sessions_db = rusqlite::Connection::open(store.path().join("sessions.db")).unwrap();
        let (config, text): (String, String) = sessions_db
            .query_row(
                "SELECT config, messages FROM sessions WHERE id=?",
                [session],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert!(!config.contains("fixture-key-from-go") && !config.contains("enc:v1:"));
        assert!(!text.contains("fixture-key-from-go") && !text.contains("enc:v1:"));
        assert!(!text.contains("continue"));
    }
    rpc(&mut input, 9, "shutdown", json!({}));
    until(&|event| event["id"] == 9);
    drop(input);
    assert!(child.wait().unwrap().success());
    stdout_reader.join().unwrap();
    fixture.join().unwrap();
}

#[tokio::test]
async fn queue_edits_advances_steers_and_recovers_without_replaying_paused_input() {
    use aiclaw_app_server::runtime::Runtime;
    use std::sync::Arc;

    let store = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let (requests_tx, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let (release_first, first_ready) = mpsc::channel();
    let fixture = thread::spawn(move || {
        for index in 0..5 {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(&stream);
            let mut size = None;
            loop {
                let mut line = String::new();
                assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    size = Some(value.trim().parse().unwrap());
                }
            }
            let mut body = vec![0; size.unwrap()];
            reader.read_exact(&mut body).unwrap();
            requests_tx
                .send(serde_json::from_slice::<Value>(&body).unwrap())
                .unwrap();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            if index == 0 {
                first_ready.recv_timeout(Duration::from_secs(5)).unwrap();
            }
            if matches!(index, 1 | 3) {
                write!(
                    stream,
                    "data: {{\"choices\":[{{\"delta\":{{\"content\":\"partial\"}}}}]}}\n\n"
                )
                .unwrap();
                stream.flush().unwrap();
                assert_eq!(stream.read(&mut [0]).unwrap(), 0);
            } else {
                write!(stream, "data: {{\"choices\":[{{\"delta\":{{\"content\":\"answer\"}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n").unwrap();
                stream.flush().unwrap();
            }
        }
    });

    let runtime = Runtime::new(store.path().to_owned(), None);
    let dispatch = |runtime: &Runtime, method: &str, params: Value| {
        runtime.dispatch(
            json!({"jsonrpc":"2.0","id":1,"method":method,"params":params})
                .to_string()
                .as_bytes(),
        )
    };
    let start = dispatch(
        &runtime,
        "session/start",
        json!({"model":{"model":"fixture","baseUrl":base_url}}),
    );
    let session = start.response.unwrap()["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    let submit = |request: &str, text: &str| {
        let mut params =
            json!({"sessionId":session,"requestId":request,"text":text,"mode":"queue"});
        if request == "second" {
            params["images"] = json!([PNG]);
        }
        dispatch(&runtime, "turn/start", params)
    };
    let (events_tx, mut events) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let notify: Arc<dyn Fn(Value) + Send + Sync> = Arc::new(move |event| {
        let _ = events_tx.send(event);
    });
    let first = submit("first", "first");
    let task = tokio::spawn(first.pending.unwrap().run(notify.clone()));
    assert_request(&mut requests, "first").await;
    let second = submit("second", "original").response.unwrap()["result"].clone();
    assert_eq!(second["queued"], true);
    assert_eq!(
        submit("second", "original").response.unwrap()["result"],
        second
    );
    assert_eq!(
        submit("third", "third").response.unwrap()["result"]["queued"],
        true
    );
    assert_eq!(
        submit("priority", "priority").response.unwrap()["result"]["queued"],
        true
    );
    assert_eq!(
        submit("paused", "paused").response.unwrap()["result"]["queued"],
        true
    );
    assert_eq!(
        submit("remove", "remove").response.unwrap()["result"]["queued"],
        true
    );
    let work = |runtime: &Runtime| {
        dispatch(runtime, "session/work", json!({"sessionId":session}))
            .response
            .unwrap()["result"]
            .clone()
    };
    let edit = |expected: &str| {
        dispatch(&runtime, "session/queueEdit", json!({"sessionId":session,"requestId":"second","text":"edited","expectedText":expected})).response.unwrap()
    };
    assert!(edit("stale")["error"].is_object());
    assert_eq!(edit("original")["result"]["edited"], true);
    assert_eq!(
        work(&runtime)["queuedRequestIds"],
        json!(["second", "third", "priority", "paused", "remove"])
    );
    assert_eq!(
        submit("second", "original").response.unwrap()["result"],
        second
    );
    assert!(submit("second", "edited").response.unwrap()["error"].is_object());
    release_first.send(()).unwrap();
    assert_request(&mut requests, "edited").await;
    wait_for_partial(&mut events).await;
    let recover = |runtime: &Runtime, request_id: &str, action: &str| {
        dispatch(
            runtime,
            "session/recover",
            json!({"sessionId":session,"requestId":request_id,"action":action}),
        )
    };
    let steer = recover(&runtime, "priority", "steer").response.unwrap();
    assert_eq!(steer["result"]["queued"], true);
    assert_request(&mut requests, "priority").await;
    assert_request(&mut requests, "third").await;
    wait_for_partial(&mut events).await;
    let id = dispatch(&runtime, "session/resume", json!({"sessionId":session}))
        .response
        .unwrap()["result"]["turnId"]
        .clone();
    assert_eq!(
        dispatch(
            &runtime,
            "turn/interrupt",
            json!({"sessionId":session,"turnId":second["turnId"]})
        )
        .response
        .unwrap()["result"]["interrupted"],
        false
    );
    assert_eq!(
        dispatch(
            &runtime,
            "turn/interrupt",
            json!({"sessionId":session,"turnId":id})
        )
        .response
        .unwrap()["result"]["interrupted"],
        true
    );
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
    assert!(requests.try_recv().is_err());
    assert_eq!(work(&runtime)["queuedRequestIds"], json!([]));
    assert!(
        std::iter::from_fn(|| events.try_recv().ok())
            .any(|event| event["method"] == "session/queueUpdated")
    );

    let db = rusqlite::Connection::open(store.path().join("sessions.db")).unwrap();
    db.execute(
        "UPDATE submissions SET state='running' WHERE request_id='first'",
        [],
    )
    .unwrap();
    let reopened = Runtime::new(store.path().to_owned(), None);
    let pending = work(&reopened)["pending"].as_array().unwrap().clone();
    assert!(
        pending
            .iter()
            .any(|item| item["requestId"] == "first" && item["state"] == "uncertain")
    );
    assert!(
        pending
            .iter()
            .any(|item| item["requestId"] == "paused" && item["state"] == "queued")
    );
    assert!(recover(&reopened, "paused", "resume").response.unwrap()["error"].is_object());
    assert_eq!(
        recover(&reopened, "first", "dismiss").response.unwrap()["result"]["dismissed"],
        true
    );
    assert_eq!(
        recover(&reopened, "remove", "dismiss").response.unwrap()["result"]["dismissed"],
        true
    );
    let resumed = recover(&reopened, "paused", "resume");
    assert!(recover(&reopened, "paused", "resume").response.unwrap()["error"].is_object());
    let task = tokio::spawn(resumed.pending.unwrap().run(notify));
    assert_request(&mut requests, "paused").await;
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
    fixture.join().unwrap();
    let history = dispatch(&reopened, "session/history", json!({"sessionId":session}))
        .response
        .unwrap();
    let texts: Vec<_> = history["result"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["kind"] == "userMessage")
        .map(|item| item["text"].as_str().unwrap())
        .collect();
    assert_eq!(texts, ["first", "edited", "priority", "third", "paused"]);
}

async fn assert_request(
    requests: &mut tokio::sync::mpsc::UnboundedReceiver<Value>,
    expected: &str,
) {
    let body = tokio::time::timeout(Duration::from_secs(5), requests.recv())
        .await
        .unwrap()
        .unwrap();
    let content = &body["messages"].as_array().unwrap().last().unwrap()["content"];
    let text = if expected == "edited" {
        assert_eq!(
            content[1]["image_url"]["url"],
            format!("data:image/png;base64,{PNG}")
        );
        content[0]["text"].as_str().unwrap()
    } else {
        content.as_str().unwrap()
    };
    assert!(text.ends_with(&format!("\n\n{expected}")));
}

async fn wait_for_partial(events: &mut tokio::sync::mpsc::UnboundedReceiver<Value>) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = events.recv().await.unwrap();
            if event["method"] == "item/delta" && event["params"]["delta"] == "partial" {
                break;
            }
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn desktop_vision_fallback_keeps_original_attachment_and_reuses_description() {
    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::{TcpListener, TcpStream},
        thread,
        time::Duration,
    };

    use aiclaw_app_server::runtime::Runtime;
    use serde_json::{Value, json};

    const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+s2ZsAAAAASUVORK5CYII=";
    const DESCRIPTION: &str = "图中可见一张蓝色便签，上面写着「复核」";
    fn http(stream: &TcpStream) -> (String, Value) {
        stream
            .set_read_timeout(Some(Duration::from_secs(4)))
            .unwrap();
        let mut reader = BufReader::new(stream);
        let mut header = String::new();
        while !header.ends_with("\r\n\r\n") {
            assert_ne!(reader.read_line(&mut header).unwrap(), 0);
        }
        let length = header
            .lines()
            .find_map(|line| {
                line.to_ascii_lowercase()
                    .strip_prefix("content-length:")
                    .map(|raw| raw.trim().parse::<usize>().unwrap())
            })
            .unwrap();
        let mut bytes = vec![0; length];
        reader.read_exact(&mut bytes).unwrap();
        (header, serde_json::from_slice(&bytes).unwrap())
    }
    fn reply(stream: &mut TcpStream, content: &str) {
        let delta = json!({"choices":[{"delta":{"content":content},"finish_reason":"stop"}]});
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {delta}\n\ndata: [DONE]\n\n").unwrap();
    }
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("agent");
    let app_db = temp.path().join("app").join("aiclaw.db");
    let dialogue = TcpListener::bind("127.0.0.1:0").unwrap();
    let visual = TcpListener::bind("127.0.0.1:0").unwrap();
    let main_endpoint = format!("http://{}/v1", dialogue.local_addr().unwrap());
    let vision_endpoint = format!("http://{}/v1", visual.local_addr().unwrap());
    let (accepted, wait_for_vision) = std::sync::mpsc::channel();
    let (release, after_stop) = std::sync::mpsc::channel();
    let describe = thread::spawn(move || {
        let (mut stream, _) = visual.accept().unwrap();
        let (header, body) = http(&stream);
        assert!(header.starts_with("POST /v1/chat/completions HTTP"));
        assert!(header.lines().any(|line| {
            line.eq_ignore_ascii_case("authorization: bearer temporary-vision-fixture-key")
        }));
        assert_eq!(body["model"], "vision-fixture");
        assert_eq!(body["messages"].as_array().unwrap().len(), 1);
        assert_eq!(
            body["messages"][0]["content"][1]["image_url"]["url"],
            format!("data:image/png;base64,{PNG}")
        );
        assert!(body.get("tools").is_none());
        assert!(!body.to_string().contains("What is in this photo?"));
        reply(&mut stream, DESCRIPTION);
        drop(stream);
        let (mut stream, _) = visual.accept().unwrap();
        let (_, body) = http(&stream);
        assert_eq!(body["model"], "vision-fixture");
        accepted.send(()).unwrap();
        after_stop.recv_timeout(Duration::from_secs(5)).unwrap();
        // A late upstream response cannot become a description after Stop.
        let _ =
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    });
    let answer = thread::spawn(move || {
        for followup in [false, true] {
            let (mut stream, _) = dialogue.accept().unwrap();
            let (_, body) = http(&stream);
            let wire = body.to_string();
            assert!(!wire.contains(PNG));
            assert!(!wire.contains("temporary-vision-fixture-key"));
            let original = body["messages"][1]["content"].as_str().unwrap();
            assert!(original.contains("What is in this photo?"));
            assert!(original.contains(DESCRIPTION));
            assert!(original.contains("separate vision model"));
            if followup {
                assert!(
                    body["messages"].as_array().unwrap().last().unwrap()["content"]
                        .as_str()
                        .unwrap()
                        .contains("Follow up")
                );
            }
            reply(&mut stream, "Found the memo.");
        }
    });
    let runtime = Runtime::new(home.clone(), Some(app_db.clone()));
    let rpc = |runtime: &Runtime, method: &str, params: Value| {
        let request = json!({"id":1, "method":method,"params":params});
        runtime.dispatch(request.to_string().as_bytes())
    };
    let created = rpc(
        &runtime,
        "provider/create",
        json!({
            "name":"Vision fixture","type":"openai-compatible","baseUrl":vision_endpoint,
            "apiKey":"temporary-vision-fixture-key","enabled":true
        }),
    )
    .response
    .unwrap();
    let provider = created["result"]["id"].as_i64().expect("vision provider");
    let session = rpc(&runtime, "session/start", json!({
        "model":{"model":"text-fixture","baseUrl":main_endpoint,"apiProtocol":"chat-completions","capabilities":{"vision":"unsupported"}}
    })).response.unwrap()["result"]["sessionId"].as_str().unwrap().to_owned();

    let input = json!({"sessionId":session,"text":"What is in this photo?","images":[PNG]});
    let unavailable = rpc(&runtime, "turn/start", input.clone()).response.unwrap();
    assert!(
        unavailable["error"]["message"]
            .as_str()
            .unwrap()
            .contains("独立看图模型")
    );
    assert_eq!(
        rpc(&runtime, "session/history", json!({"sessionId":session}))
            .response
            .unwrap()["result"]["items"],
        Value::Null
    );

    runtime.set_desktop_roles(Some(
        json!({"vision":{"providerId":provider,"model":"vision-fixture"}}),
    ));
    let turn = rpc(&runtime, "turn/start", input);
    assert!(turn.response.unwrap()["error"].is_null());
    tokio::time::timeout(
        Duration::from_secs(5),
        turn.pending.unwrap().run(std::sync::Arc::new(|_| {})),
    )
    .await
    .unwrap();

    let reopened = Runtime::new(home, Some(app_db));
    let history = rpc(&reopened, "session/history", json!({"sessionId":session}))
        .response
        .unwrap();
    let items = history["result"]["items"].as_array().unwrap();
    assert_eq!(items[0]["images"], json!([PNG]));
    assert_eq!(items[0]["text"], "What is in this photo?");
    assert!(!history.to_string().contains(DESCRIPTION));
    assert_eq!(items.last().unwrap()["text"], "Found the memo.");

    let followup = rpc(
        &reopened,
        "turn/start",
        json!({"sessionId":session,"text":"Follow up"}),
    );
    assert!(followup.response.unwrap()["error"].is_null());
    tokio::time::timeout(
        Duration::from_secs(5),
        followup.pending.unwrap().run(std::sync::Arc::new(|_| {})),
    )
    .await
    .unwrap();
    let canceled = rpc(
        &runtime,
        "turn/start",
        json!({
            "sessionId":session,"text":"Cancel this image","images":[PNG]
        }),
    );
    let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
    let capture = events.clone();
    let task = tokio::spawn(
        canceled
            .pending
            .unwrap()
            .run(std::sync::Arc::new(move |event| {
                capture.lock().unwrap().push(event);
            })),
    );
    tokio::task::spawn_blocking(move || {
        wait_for_vision
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
    })
    .await
    .unwrap();
    let stop = rpc(&runtime, "turn/interrupt", json!({"sessionId":session}))
        .response
        .unwrap();
    assert!(stop["error"].is_null());
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
    release.send(()).unwrap();
    assert!(
        events.lock().unwrap().iter().any(
            |event| event["method"] == "turn/completed" && event["params"]["error"] == "已中断"
        )
    );
    let history = rpc(&reopened, "session/history", json!({"sessionId":session}))
        .response
        .unwrap();
    assert_eq!(
        history["result"]["items"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()["text"],
        "Cancel this image"
    );
    describe.join().unwrap();
    answer.join().unwrap();
}
