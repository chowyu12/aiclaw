use std::sync::{Arc, Mutex};

use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::{mpsc, oneshot},
};
use tokio_tungstenite::{
    accept_hdr_async,
    tungstenite::handshake::server::{Request, Response},
};

use super::*;

#[derive(Default)]
struct Calls {
    opened: Vec<Value>,
    model: Vec<Value>,
    replies: Vec<Value>,
}

struct Event {
    body: Value,
    ack: oneshot::Sender<Value>,
}

#[tokio::test]
async fn stream_registers_private_and_mentioned_chats_and_deduplicates_after_reconnect() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("aiclaw.db");
    let runtime = Runtime::new(temp.path().join("agent"), Some(path.clone()))
        .with_desktop_mail()
        .with_desktop_channels()
        .unwrap();
    let call = |method: &str, params: Value| {
        let frame = json!({"jsonrpc":"2.0","id":1,"method":method,"params":params});
        let result = runtime
            .dispatch(frame.to_string().as_bytes())
            .response
            .unwrap();
        assert!(result["error"].is_null(), "{method}: {result}");
        result["result"].clone()
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let (reconnected, mut sockets) = mpsc::unbounded_channel();
    let calls = Arc::new(Mutex::new(Calls::default()));
    let fixture = calls.clone();
    let server = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(request(stream, fixture.clone(), reconnected.clone()));
        }
    });
    let owner = "440d7d8a-0672-5ee7-a0b8-088c0ca201b6";
    let provider = call(
        "provider/create",
        json!({"name":"Fixture","type":"openai-compatible","enabled":true,
        "baseUrl":format!("{endpoint}/v1"),"apiKey":"fixture-model-key"}),
    );
    let connection = call(
        "channel/connectionCreate",
        json!({"pluginUuid":owner,"name":"Fixture"}),
    );
    let connection = connection["uuid"].as_str().unwrap();
    for (key, value) in [
        ("client_id", "fixture-app-id"),
        ("client_secret", "fixture-app-secret"),
    ] {
        call(
            "plugin/setConfig",
            json!({"uuid":owner,"connectionId":connection,"key":key,"value":value}),
        );
    }
    call("plugin/toggle", json!({"uuid":owner,"enabled":true}));
    let store = Store::new(path.clone());
    let worker_store = store.clone();
    let worker_runtime = runtime.clone();
    let worker = tokio::spawn(async move {
        worker_store
            .run_dingtalk_at(
                worker_runtime,
                Arc::new(|_| {}),
                &format!("{endpoint}/gateway"),
                Some(&endpoint),
            )
            .await;
    });
    let mut socket = time::timeout(Duration::from_secs(10), sockets.recv())
        .await
        .unwrap()
        .unwrap();
    let ping = send(&socket, json!({"type":"SYSTEM","headers":{"topic":"ping","messageId":"heartbeat"},"data":"ping-data"})).await;
    assert_eq!(
        ping,
        json!({"code":200,"headers":{"messageId":"heartbeat","contentType":"application/json"},"message":"ok","data":"ping-data"})
    );
    let malformed = send(
        &socket,
        json!({"type":"CALLBACK","headers":{"topic":TOPIC,"messageId":"bad"},"data":"{"}),
    )
    .await;
    assert_eq!(malformed["code"], 400);

    let listing = || call("channel/bindings", json!({}))["bindings"].clone();
    assert_eq!(
        send(
            &socket,
            callback("group/quiet", "room", "2", false, "quiet")
        )
        .await["code"],
        200
    );
    assert_eq!(listing(), json!([]));
    assert_eq!(
        send(
            &socket,
            callback("first-private", "direct", "1", false, "hello")
        )
        .await["code"],
        200
    );
    assert_eq!(
        send(
            &socket,
            callback("first-group", "room", "2", true, "hello group")
        )
        .await["code"],
        200
    );
    let registered = listing();
    let bindings = registered.as_array().unwrap();
    assert_eq!(bindings.len(), 2);
    assert!(bindings.iter().all(|entry| entry["allowed"] == false));
    assert!(calls.lock().unwrap().model.is_empty());
    assert!(calls.lock().unwrap().replies.is_empty());

    let key = |external| {
        json!({"pluginUuid":owner,"channelId":"dingtalk","connectionId":connection,
        "externalKey":external,"providerId":provider["id"],"model":"test","approvalPolicy":"never"})
    };
    for external in ["direct", "room"] {
        call("channel/authorize", key(external));
    }
    let group = callback("group-one", "room", "2", true, "mention the bot");
    let direct = callback("private-one", "direct", "1", false, "direct message");
    assert_eq!(send(&socket, group.clone()).await["code"], 200);
    assert_eq!(send(&socket, direct).await["code"], 200);
    eventually(|| calls.lock().unwrap().replies.len() == 2).await;
    {
        let fixture = calls.lock().unwrap();
        assert_eq!(
            fixture.opened[0]["subscriptions"],
            json!([{"type":"CALLBACK","topic":TOPIC}])
        );
        assert_eq!(fixture.opened[0]["clientId"], "fixture-app-id");
        assert_eq!(fixture.opened[0]["clientSecret"], "fixture-app-secret");
        assert!(
            fixture
                .replies
                .iter()
                .all(|reply| reply
                    == &json!({"msgtype":"text","text":{"content":"reply from Rust"}}))
        );
        assert!(
            fixture
                .model
                .iter()
                .all(|model| model.get("tools").is_none()
                    && !model.to_string().contains("fixture-app-secret"))
        );
    }
    let _ = socket.send(Event {
        body: json!({"type":"SYSTEM","headers":{"topic":"disconnect"}}),
        ack: oneshot::channel().0,
    });
    socket = time::timeout(Duration::from_secs(10), sockets.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(send(&socket, group).await["code"], 200);
    call("channel/revoke", key("room"));
    assert_eq!(
        send(
            &socket,
            callback("after-revoke", "room", "2", true, "revoked")
        )
        .await["code"],
        200
    );
    assert!(!listing().to_string().contains("sessionWebhook"));
    let receipts: i64 = Connection::open(&path)
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM rust_channel_receipts WHERE channel_id='dingtalk'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(receipts, 5);
    call("plugin/toggle", json!({"uuid":owner,"enabled":false}));
    eventually(|| store.request("channel/status", &json!({})).unwrap()["channels"] == json!([]))
        .await;
    assert_eq!(calls.lock().unwrap().model.len(), 2);
    assert_eq!(calls.lock().unwrap().replies.len(), 2);
    store.stop();
    time::timeout(Duration::from_secs(5), worker)
        .await
        .unwrap()
        .unwrap();
    server.abort();
}

fn callback(id: &str, external: &str, kind: &str, mentioned: bool, text: &str) -> Value {
    json!({"type":"CALLBACK","headers":{"messageId":id,"topic":TOPIC},"data":json!({
        "msgId":id,"conversationId":external,"conversationType":kind,"senderId":"fixture-sender",
        "senderNick":"Fixture user","isInAtList":mentioned,"msgtype":"text","text":{"content":text},
        "sessionWebhook":"https://oapi.dingtalk.com/robot/sendBySession?session=secret"
    }).to_string()})
}

async fn send(socket: &mpsc::UnboundedSender<Event>, body: Value) -> Value {
    let (ack, response) = oneshot::channel();
    socket.send(Event { body, ack }).unwrap();
    time::timeout(Duration::from_secs(5), response)
        .await
        .unwrap()
        .unwrap()
}

async fn eventually(mut predicate: impl FnMut() -> bool) {
    time::timeout(Duration::from_secs(10), async {
        while !predicate() {
            time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
}

async fn request(
    stream: TcpStream,
    calls: Arc<Mutex<Calls>>,
    sockets: mpsc::UnboundedSender<mpsc::UnboundedSender<Event>>,
) {
    let mut first = [0; 4];
    let Ok(length) = stream.peek(&mut first).await else {
        return;
    };
    if length != 0 && first[0] == b'G' {
        websocket(stream, sockets).await;
        return;
    }
    let mut stream = BufReader::new(stream);
    let mut request = String::new();
    stream.read_line(&mut request).await.unwrap();
    let mut length = 0usize;
    loop {
        let mut header = String::new();
        if stream.read_line(&mut header).await.unwrap() == 0 || header == "\r\n" {
            break;
        }
        if let Some(value) = header.to_ascii_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse().unwrap();
        }
    }
    let mut bytes = vec![0; length];
    stream.read_exact(&mut bytes).await.unwrap();
    let incoming: Value = serde_json::from_slice(&bytes).unwrap();
    let (mime, body) = match request.split_whitespace().nth(1) {
        Some("/gateway") => {
            calls.lock().unwrap().opened.push(incoming);
            ("application/json",json!({"endpoint":"wss://stream.dingtalk.com/live?extra=yes&ticket=stale","ticket":"ticket+/&"}).to_string())
        }
        Some("/robot/sendBySession") => {
            calls.lock().unwrap().replies.push(incoming);
            ("application/json", json!({"errcode":0}).to_string())
        }
        Some("/v1/chat/completions") => {
            calls.lock().unwrap().model.push(incoming);
            (
                "text/event-stream",
                format!(
                    "data: {}\n\ndata: [DONE]\n\n",
                    json!({"choices":[{"delta":{"content":"reply from Rust"},"finish_reason":"stop"}]})
                ),
            )
        }
        other => panic!("unexpected endpoint: {other:?}"),
    };
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.get_mut().write_all(response.as_bytes()).await;
}

async fn websocket(
    stream: TcpStream,
    sockets: mpsc::UnboundedSender<mpsc::UnboundedSender<Event>>,
) {
    let mut socket = accept_hdr_async(stream, |request: &Request, response: Response| {
        assert_eq!(request.uri().path(), "/live");
        assert_eq!(
            request.uri().query(),
            Some("extra=yes&ticket=ticket%2B%2F%26")
        );
        Ok(response)
    })
    .await
    .unwrap();
    socket.send(Message::Ping(vec![1, 2].into())).await.unwrap();
    assert_eq!(
        socket.next().await.unwrap().unwrap(),
        Message::Pong(vec![1, 2].into())
    );
    let (mut tx, mut rx) = socket.split();
    let (send, mut events) = mpsc::unbounded_channel::<Event>();
    sockets.send(send).unwrap();
    loop {
        tokio::select! {
            incoming = events.recv() => {
                let Some(event) = incoming else { break; };
                tx.send(Message::text(event.body.to_string())).await.unwrap();
                if event.body["headers"]["topic"] == "disconnect" { break; }
                let result = rx.next().await.unwrap().unwrap().into_text().unwrap();
                let _ = event.ack.send(serde_json::from_str(&result).unwrap());
            }
            _ = rx.next() => break,
        }
    }
}

#[test]
fn transport_endpoints_exclude_other_hosts_ports_and_paths() {
    assert!(service_url("wss://stream.dingtalk.com/live", "wss").is_ok());
    assert!(
        service_url(
            "https://oapi.dingtalk.com/robot/sendBySession?token=x",
            "https"
        )
        .is_ok()
    );
    assert!(service_url("wss://stream.dingtalk.com.evil.test/live", "wss").is_err());
    assert!(service_url("wss://stream.dingtalk.com:8080/live", "wss").is_err());
    assert!(service_url("https://oapi.dingtalk.com/redirect", "https").is_err());
    assert!(
        service_url(
            "https://private@oapi.dingtalk.com/robot/sendBySession",
            "https"
        )
        .is_err()
    );
}
