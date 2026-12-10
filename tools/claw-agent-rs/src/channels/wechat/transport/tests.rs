use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::Notify as Signal,
};

use super::*;

#[derive(Default)]
struct Fixture {
    batches: VecDeque<Value>,
    cursors: Vec<String>,
    replies: Vec<Value>,
    typing: Vec<Value>,
    model: Vec<Value>,
}

#[tokio::test]
async fn wechat_registers_then_replies_once_and_honors_revocation() {
    let temp = tempfile::tempdir().unwrap();
    let db_path = temp.path().join("aiclaw.db");
    let runtime = Runtime::new(temp.path().join("agent"), Some(db_path.clone()))
        .with_desktop_mail()
        .with_desktop_channels()
        .unwrap();
    let call = |method: &str, params: Value| {
        let frame = json!({"jsonrpc":"2.0","method":method,"id":1,"params":params});
        let response = runtime
            .dispatch(frame.to_string().as_bytes())
            .response
            .unwrap();
        assert!(response["error"].is_null(), "{method}: {response}");
        response["result"].clone()
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let fixture = Arc::new(Mutex::new(Fixture::default()));
    let (model_started, mut model_requests) = tokio::sync::mpsc::unbounded_channel();
    let release_model = Arc::new(Signal::new());
    let received = fixture.clone();
    let release = release_model.clone();
    let server = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(handle(
                stream,
                received.clone(),
                model_started.clone(),
                release.clone(),
            ));
        }
    });
    let provider = call(
        "provider/create",
        json!({
            "name":"Fixture","type":"openai-compatible","enabled":true,
            "baseUrl":format!("{endpoint}/v1"),"apiKey":"model-fixture-key"
        }),
    );
    let owner = "06fc568e-2acb-50b7-85df-081b738f61b3";
    let connection = call(
        "channel/connectionCreate",
        json!({"pluginUuid":owner,"name":"微信测试连接"}),
    );
    let connection = connection["uuid"].as_str().unwrap();
    for (key, value) in [
        ("bot_token", "bot-fixture-token"),
        ("ilink_bot_id", "fixture-bot"),
    ] {
        call(
            "plugin/setConfig",
            json!({"uuid":owner,"connectionId":connection,"key":key,"value":value}),
        );
    }
    call("plugin/toggle", json!({"uuid":owner,"enabled":true}));

    let message = |id: u64, text: &str| {
        json!({
            "message_type":1, "from_user_id":"fixture-sender", "message_id":id, "context_token":"context-fixture-token",
            "item_list":[{"type":1,"text_item":{"text":text}, "ref_msg":{"message_item":{"type":3,"voice_item":{"text":"quoted voice"}}}}]
        })
    };
    fixture
        .lock()
        .unwrap()
        .batches
        .push_back(batch("first", [message(10, "register")]));
    let store = Store::new(db_path.clone());
    let worker_store = store.clone();
    let worker_runtime = runtime.clone();
    let worker = tokio::spawn(async move {
        worker_store
            .run_wechat_at(worker_runtime, Arc::new(|_| {}), Some(&endpoint))
            .await;
    });
    let bindings = || call("channel/bindings", json!({}))["bindings"].clone();
    eventually(|| bindings().as_array().is_some_and(|rows| rows.len() == 1)).await;
    assert_eq!(bindings()[0]["externalKey"], "fixture-sender");
    assert_eq!(bindings()[0]["allowed"], false);
    assert!(fixture.lock().unwrap().model.is_empty());
    assert!(fixture.lock().unwrap().replies.is_empty());
    let route = json!({"pluginUuid":owner,"connectionId":connection,"channelId":"wechat","externalKey":"fixture-sender",
        "providerId":provider["id"],"model":"fixture","approvalPolicy":"bypass"});
    call("channel/authorize", route.clone());

    fixture.lock().unwrap().batches.push_back(batch(
        "second",
        [
            message(10, "replayed registration"),
            message(11, "first allowed"),
            message(12, "second allowed"),
        ],
    ));
    eventually(|| fixture.lock().unwrap().replies.len() == 2).await;
    let session = bindings()[0]["sessionId"].as_str().unwrap().to_owned();
    assert!(session.starts_with("c_"));
    {
        let state = fixture.lock().unwrap();
        assert_eq!(state.model.len(), 2);
        let reply = &state.replies[0]["msg"];
        assert_eq!(reply["from_user_id"], "fixture-bot");
        assert_eq!(reply["to_user_id"], "fixture-sender");
        assert_eq!(reply["context_token"], "context-fixture-token");
        assert_eq!(reply["message_type"], 2);
        assert_eq!(reply["message_state"], 2);
        assert_eq!(
            reply["item_list"][0]["text_item"]["text"],
            "reply from Rust"
        );
        assert_ne!(reply["client_id"], state.replies[1]["msg"]["client_id"]);
        for model in &state.model {
            let request = model.to_string();
            assert!(model.get("tools").is_none());
            assert!(request.contains("quoted voice"));
            assert!(!request.contains("replayed registration"));
            assert!(!request.contains("fixture-token"));
        }
    }

    fixture
        .lock()
        .unwrap()
        .batches
        .push_back(batch("third", [message(13, "blocked reply")]));
    time::timeout(Duration::from_secs(10), async {
        for count in 1..=3 {
            assert_eq!(model_requests.recv().await, Some(count));
        }
    })
    .await
    .unwrap();
    eventually(|| !fixture.lock().unwrap().typing.is_empty()).await;
    call("channel/revoke", route);
    release_model.notify_one();
    eventually(|| {
        fixture
            .lock()
            .unwrap()
            .cursors
            .iter()
            .any(|cursor| cursor == "third")
    })
    .await;
    assert_eq!(fixture.lock().unwrap().replies.len(), 2);
    let status = store.request("channel/status", &json!({})).unwrap();
    assert_eq!(status["channels"][0]["state"], "running");
    assert!(!status.to_string().contains("fixture-token"));

    // Reopening the store uses the same durable cursor and does not persist context tokens.
    let db = Connection::open(&db_path).unwrap();
    let bot = Bot::load(&store, &db, connection).unwrap().unwrap();
    assert_eq!(bot.cursor(&db, &bot.key()).unwrap(), "third");
    let receipts: i64 = db
        .query_row("SELECT COUNT(*) FROM rust_wechat_receipts", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(receipts, 4);
    assert!(
        !std::fs::read(&db_path)
            .unwrap()
            .windows(b"context-fixture-token".len())
            .any(|window| window == b"context-fixture-token")
    );
    call("plugin/toggle", json!({"uuid":owner,"enabled":false}));
    eventually(|| store.request("channel/status", &json!({})).unwrap()["channels"] == json!([]))
        .await;
    store.stop();
    time::timeout(Duration::from_secs(5), worker)
        .await
        .unwrap()
        .unwrap();
    server.abort();
}

fn batch<const N: usize>(cursor: &str, messages: [Value; N]) -> Value {
    json!({"ret":0,"get_updates_buf":cursor,"msgs":messages.as_slice()})
}

async fn eventually(mut check: impl FnMut() -> bool) {
    time::timeout(Duration::from_secs(10), async {
        while !check() {
            time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("fixture state reached");
}

async fn handle(
    stream: TcpStream,
    fixture: Arc<Mutex<Fixture>>,
    model_started: tokio::sync::mpsc::UnboundedSender<usize>,
    release: Arc<Signal>,
) {
    let mut reader = BufReader::new(stream);
    let mut first = String::new();
    if reader.read_line(&mut first).await.unwrap() == 0 {
        return;
    }
    let mut length = 0;
    let mut authorized = false;
    let mut auth_type = false;
    let mut uin = false;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
            break;
        }
        let header = line.to_ascii_lowercase();
        if let Some(value) = header.strip_prefix("content-length:") {
            length = value.trim().parse().unwrap();
        }
        authorized |= header.trim() == "authorization: bearer bot-fixture-token";
        auth_type |= header.trim() == "authorizationtype: ilink_bot_token";
        if let Some(value) = header.strip_prefix("x-wechat-uin:") {
            uin = !value.trim().is_empty();
        }
    }
    let mut body = vec![0; length];
    if reader.read_exact(&mut body).await.is_err() {
        return;
    }
    let input: Value = serde_json::from_slice(&body).unwrap();
    let path = first.split_whitespace().nth(1).unwrap();
    if path.starts_with("/ilink/") {
        assert!(authorized && auth_type && uin);
        assert_eq!(input["base_info"]["channel_version"], VERSION);
    }
    let (kind, body) = match path {
        "/ilink/bot/getupdates" => {
            let mut state = fixture.lock().unwrap();
            state
                .cursors
                .push(input["get_updates_buf"].as_str().unwrap().into());
            let result = state
                .batches
                .pop_front()
                .unwrap_or_else(|| json!({"ret":0}));
            ("application/json", result.to_string())
        }
        "/ilink/bot/getconfig" => {
            assert_eq!(input["ilink_user_id"], "fixture-sender");
            assert_eq!(input["context_token"], "context-fixture-token");
            (
                "application/json",
                json!({"ret":0,"typing_ticket":"fixture-ticket"}).to_string(),
            )
        }
        "/ilink/bot/sendtyping" => {
            assert_eq!(input["typing_ticket"], "fixture-ticket");
            assert_eq!(input["status"], 1);
            fixture.lock().unwrap().typing.push(input);
            ("application/json", json!({"ret":0}).to_string())
        }
        "/ilink/bot/sendmessage" => {
            fixture.lock().unwrap().replies.push(input);
            ("application/json", json!({"ret":0}).to_string())
        }
        "/v1/chat/completions" => {
            let count = {
                let mut state = fixture.lock().unwrap();
                state.model.push(input);
                state.model.len()
            };
            model_started.send(count).unwrap();
            if count == 3 {
                release.notified().await;
            }
            (
                "text/event-stream",
                format!(
                    "data: {}\n\ndata: [DONE]\n\n",
                    json!({"choices":[{"delta":{"content":"reply from Rust"},"finish_reason":"stop"}]})
                ),
            )
        }
        _ => panic!("unexpected fixture endpoint {path}"),
    };
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = reader.get_mut().write_all(response.as_bytes()).await;
}
