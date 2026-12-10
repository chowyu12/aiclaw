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
    let store = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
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
            assert!(request_line.starts_with("POST /v1/chat/completions "));
            let mut size = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    size = value.trim().parse().unwrap();
                }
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

    rpc(
        &mut input,
        1,
        "session/start",
        json!({"model":{"model":"test","baseUrl":base_url}}),
    );
    let start = next();
    let session = start["result"]["sessionId"].as_str().unwrap();
    let message =
        json!({"sessionId": session,"requestId":"first","text":"你好","timeZone":"Asia/Kathmandu"});
    rpc(&mut input, 2, "turn/start", message.clone());
    let ack = next();
    let turn = ack["result"]["turnId"].as_str().unwrap();
    assert_eq!(next()["method"], "turn/started");
    let body = seen_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(
        body["messages"][1]["content"]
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

    rpc(
        &mut input,
        5,
        "turn/start",
        json!({"sessionId":session,"requestId":"second","text":"继续"}),
    );
    let ack = next();
    let turn = ack["result"]["turnId"].as_str().unwrap();
    let body = seen_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(
        body["messages"][2],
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
    rpc(&mut input, 9, "shutdown", json!({}));
    assert_eq!(next()["id"], 9);
    drop(input);
    assert!(child.wait().unwrap().success());
    stdout_reader.join().unwrap();
    fixture.join().unwrap();
}
