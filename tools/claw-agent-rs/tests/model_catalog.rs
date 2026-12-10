use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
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

fn read_request(stream: &TcpStream) -> String {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let mut headers = line;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        if line == "\r\n" || line.is_empty() {
            break;
        }
        headers.push_str(&line);
    }
    if let Some(length) = headers.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("content-length")
            .then(|| value.trim().parse::<usize>().unwrap())
    }) {
        reader.read_exact(&mut vec![0; length]).unwrap();
    }
    headers
}

fn catalog_response(stream: &mut TcpStream) {
    let body =
        json!({"data":[{"id":"chat","context_length":123456,"supported_parameters":["tools"],
        "architecture":{"input_modalities":["text","image"]}},
        {"id":"new-model"},{"id":"chat"}]})
        .to_string();
    write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
    stream.flush().unwrap();
}

#[test]
fn catalog_fetch_does_not_block_interrupt_and_rejects_stale_endpoint_cache() {
    let home = tempfile::tempdir().unwrap();
    let catalog_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let model_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let catalog_base = format!("http://{}/v1", catalog_listener.local_addr().unwrap());
    let model_base = format!("http://{}/v1", model_listener.local_addr().unwrap());
    let (get_started, pending) = mpsc::channel();
    let (finish_get, finish) = mpsc::channel();
    let catalog = thread::spawn(move || {
        for _ in 0..2 {
            let (mut stream, _) = catalog_listener.accept().unwrap();
            let headers = read_request(&stream);
            assert!(headers.starts_with("GET /v1/models "));
            assert!(
                headers
                    .to_ascii_lowercase()
                    .contains("authorization: bearer catalog-secret")
            );
            get_started.send(()).unwrap();
            finish.recv_timeout(Duration::from_secs(5)).unwrap();
            catalog_response(&mut stream);
        }
    });
    let model = thread::spawn(move || {
        let (mut stream, _) = model_listener.accept().unwrap();
        assert!(read_request(&stream).starts_with("POST /v1/chat/completions "));
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {{\"choices\":[{{\"delta\":{{\"content\":\"partial\"}}}}]}}\n\n").unwrap();
        stream.flush().unwrap();
        assert_eq!(stream.read(&mut [0; 1]).unwrap(), 0);
    });

    let mut child = Command::new(env!("CARGO_BIN_EXE_aiclaw-app-server"))
        .arg("serve")
        .arg(format!("--data-home={}", home.path().display()))
        .arg(format!(
            "--app-db={}",
            home.path().join("aiclaw.db").display()
        ))
        .env_remove("AICLAW_MASTER_KEY")
        .env_remove("AICLAW_LLM_KEY")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let output = child.stdout.take().unwrap();
    let (events_tx, events) = mpsc::channel();
    let reader = thread::spawn(move || {
        for line in BufReader::new(output).lines().map_while(Result::ok) {
            assert!(!line.contains("catalog-secret"));
            if events_tx
                .send(serde_json::from_str::<Value>(&line).unwrap())
                .is_err()
            {
                break;
            }
        }
    });
    let until = |test: &dyn Fn(&Value) -> bool| loop {
        let value = events.recv_timeout(Duration::from_secs(5)).unwrap();
        if test(&value) {
            break value;
        }
    };
    rpc(
        &mut input,
        1,
        "provider/create",
        json!({"name":"fixture","baseUrl":catalog_base,"apiKey":"catalog-secret","models":["chat"]}),
    );
    let provider = until(&|frame| frame["id"] == 1)["result"]["id"]
        .as_i64()
        .unwrap();
    rpc(
        &mut input,
        2,
        "session/start",
        json!({"model":{"model":"direct","baseUrl":model_base}}),
    );
    let start = until(&|frame| frame["id"] == 2);
    let session = start["result"]["sessionId"].as_str().unwrap();
    rpc(
        &mut input,
        3,
        "turn/start",
        json!({"sessionId":session,"text":"start","requestId":"one"}),
    );
    let ack = until(&|frame| frame["id"] == 3);
    let turn = ack["result"]["turnId"].as_str().unwrap();
    assert_eq!(
        until(&|frame| frame["method"] == "item/delta")["params"]["delta"],
        "partial"
    );
    rpc(&mut input, 4, "provider/models", json!({"id":provider}));
    pending.recv_timeout(Duration::from_secs(5)).unwrap();
    rpc(
        &mut input,
        5,
        "turn/interrupt",
        json!({"sessionId":session,"turnId":turn}),
    );
    let mut interrupted = false;
    let mut completed = false;
    while !interrupted || !completed {
        let frame = events.recv_timeout(Duration::from_secs(5)).unwrap();
        if frame["id"] == 5 {
            assert_eq!(frame["result"]["interrupted"], true);
            interrupted = true;
        }
        if frame["method"] == "turn/completed" {
            assert_eq!(frame["params"]["error"], "已中断");
            completed = true;
        }
    }
    finish_get.send(()).unwrap();
    let models = until(&|frame| frame["id"] == 4);
    assert_eq!(models["result"]["models"], json!(["chat", "new-model"]));
    assert_eq!(models["result"]["provider"]["models"], json!(["chat"]));
    let caps = &models["result"]["provider"]["modelRoutes"]["chat"]["capabilities"];
    assert_eq!(caps["contextWindow"], 123456);
    assert_eq!(caps["vision"], "supported");
    assert_eq!(caps["tools"], "supported");

    rpc(&mut input, 6, "provider/models", json!({"id":provider}));
    pending.recv_timeout(Duration::from_secs(5)).unwrap();
    rpc(
        &mut input,
        7,
        "provider/update",
        json!({"id":provider,"baseUrl":"http://127.0.0.1:1/v1"}),
    );
    assert!(until(&|frame| frame["id"] == 7)["error"].is_null());
    finish_get.send(()).unwrap();
    assert!(
        until(&|frame| frame["id"] == 6)["error"]["message"]
            .as_str()
            .unwrap()
            .contains("已变化")
    );
    rpc(&mut input, 8, "provider/list", json!({}));
    let providers = until(&|frame| frame["id"] == 8);
    assert!(
        providers["result"]["providers"][0]["modelRoutes"]["chat"]["capabilities"]["contextWindow"]
            .is_null()
    );
    rpc(&mut input, 9, "shutdown", json!({}));
    until(&|frame| frame["id"] == 9);
    drop(input);
    assert!(child.wait().unwrap().success());
    catalog.join().unwrap();
    model.join().unwrap();
    reader.join().unwrap();
}
