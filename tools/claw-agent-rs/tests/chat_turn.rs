use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};

use serde_json::{Value, json};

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
    run_turns(false, false);
}

#[test]
fn encrypted_provider_uses_latest_saved_endpoint_without_exposing_key() {
    run_turns(true, false);
}

#[test]
fn responses_text_turn_streams_and_can_be_interrupted() {
    run_turns(false, true);
}

fn run_turns(saved_provider: bool, responses: bool) {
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
            let expected_path = match (saved_provider, responses, attempt) {
                (_, true, _) => "/v1/responses",
                (true, false, 1) => "/v1/new/chat/completions",
                _ => "/v1/chat/completions",
            };
            assert!(
                request_line.starts_with(&format!("POST {expected_path} ")),
                "{request_line}"
            );
            let mut size = 0;
            let mut authorization = String::new();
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

    let mut child = Command::new(env!("CARGO_BIN_EXE_aiclaw-app-server"))
        .arg("serve")
        .arg(format!("--data-home={}", store.path().display()))
        .arg(format!("--app-db={}", app_db.display()))
        .env_remove("AICLAW_MASTER_KEY")
        .env_remove("AICLAW_LLM_KEY")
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
        json!({"model":"test","baseUrl":base_url,"apiProtocol": if responses {"responses"} else {"chat-completions"}})
    };
    rpc(&mut input, 1, "session/start", json!({"model":model}));
    let start = next();
    let session = start["result"]["sessionId"].as_str().unwrap();
    let message =
        json!({"sessionId": session,"requestId":"first","text":"你好","timeZone":"Asia/Kathmandu"});
    rpc(&mut input, 2, "turn/start", message.clone());
    let ack = next();
    let turn = ack["result"]["turnId"].as_str().unwrap();
    assert_eq!(next()["method"], "turn/started");
    let body = seen_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let messages = if responses { "input" } else { "messages" };
    if responses {
        assert_eq!(body["store"], false);
    }
    assert!(
        body[messages][1]["content"]
            .as_str()
            .unwrap()
            .contains("UTC+05:45")
    );
    let mut reply = String::new();
    let complete = loop {
        let event = next();
        match event["method"].as_str() {
            Some("item/delta") => reply.push_str(event["params"]["delta"].as_str().unwrap()),
            Some("turn/completed") => break event,
            _ => {}
        }
    };
    assert_eq!(reply, "你好");
    assert!(complete["params"]["error"].is_null());

    rpc(&mut input, 3, "turn/start", message);
    assert_eq!(next()["result"]["turnId"], turn);
    rpc(
        &mut input,
        4,
        "session/history",
        json!({"sessionId":session}),
    );
    let history = next();
    assert_eq!(history["result"]["items"][0]["text"], "你好");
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
    if !saved_provider {
        assert_eq!(body["model"], "replacement");
        if responses {
            assert_eq!(body["reasoning"]["effort"], "low");
        } else {
            assert_eq!(body["reasoning_effort"], "low");
        }
    }
    assert_eq!(
        body[messages][2],
        json!({"role":"assistant","content":"你好"})
    );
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
    let history = next();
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
            next()["error"]["message"]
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
    assert_eq!(next()["id"], 9);
    drop(input);
    assert!(child.wait().unwrap().success());
    stdout_reader.join().unwrap();
    fixture.join().unwrap();
}
