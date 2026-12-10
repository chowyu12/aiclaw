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

use super::wire::Header;
use super::*;

#[derive(Default)]
struct Calls {
    tokens: usize,
    replies: Vec<(String, Value)>,
    models: Vec<Value>,
}

struct Exchange {
    frames: Vec<Frame>,
    ack: oneshot::Sender<Frame>,
}

#[tokio::test]
async fn long_connection_acks_fragments_and_replies_in_the_authorized_thread() {
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join("app.db");
    let runtime = Runtime::new(tmp.path().join("agent"), Some(db.clone()))
        .with_desktop_mail()
        .with_desktop_channels()
        .unwrap();
    let call = |method: &str, params: Value| {
        let request = json!({"jsonrpc":"2.0","id":1,"method":method,"params":params});
        let result = runtime
            .dispatch(request.to_string().as_bytes())
            .response
            .unwrap();
        assert!(result["error"].is_null(), "{method}: {result}");
        result["result"].clone()
    };
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", server.local_addr().unwrap());
    let ws_server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_base = format!("http://{}", ws_server.local_addr().unwrap());
    let (announce, mut sockets) = mpsc::unbounded_channel();
    let websocket_listener = tokio::spawn(async move {
        while let Ok((stream, _)) = ws_server.accept().await {
            tokio::spawn(websocket(stream, announce.clone()));
        }
    });
    let calls = Arc::new(Mutex::new(Calls::default()));
    let collected = calls.clone();
    let listener = tokio::spawn(async move {
        while let Ok((stream, _)) = server.accept().await {
            tokio::spawn(request(stream, collected.clone()));
        }
    });
    let provider = call(
        "provider/create",
        json!({"name":"Fixture","type":"openai-compatible","enabled":true,
        "baseUrl":format!("{base}/v1"),"apiKey":"fixture-model-key"}),
    );
    let owner = "d1862d79-492c-515a-83e9-234cc83ee71a";
    let connection = call(
        "channel/connectionCreate",
        json!({"pluginUuid":owner,"name":"Fixture"}),
    );
    let connection = connection["uuid"].as_str().unwrap();
    for (key, value) in [("app_id", "fixture-app"), ("app_secret", "fixture-secret")] {
        call(
            "plugin/setConfig",
            json!({"uuid":owner,"connectionId":connection,"key":key,"value":value}),
        );
    }
    call("plugin/toggle", json!({"uuid":owner,"enabled":true}));
    let store = Store::new(db);
    let background = store.clone();
    let worker_runtime = runtime.clone();
    let worker = tokio::spawn(async move {
        background
            .run_feishu_at(worker_runtime, Arc::new(|_| {}), &base, Some(&ws_base))
            .await;
    });
    let socket = time::timeout(Duration::from_secs(8), sockets.recv())
        .await
        .unwrap()
        .unwrap();
    let bindings = || call("channel/bindings", json!({}))["bindings"].clone();
    let untargeted = event("group-quiet", "group", Some("topic"), "someone-else");
    assert_eq!(exchange(&socket, [frame(1, untargeted)]).await["code"], 200);
    assert_eq!(bindings(), json!([]));

    let group = event("group-first", "group", Some("topic"), "fixture-bot");
    assert_eq!(exchange(&socket, [frame(2, group)]).await["code"], 200);
    let direct = event("direct-first", "p2p", None, "");
    assert_eq!(exchange(&socket, [frame(3, direct)]).await["code"], 200);
    assert_eq!(bindings().as_array().unwrap().len(), 2);
    assert!(
        bindings()
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["allowed"] == false)
    );
    assert!(calls.lock().unwrap().models.is_empty());

    let route = |external| {
        json!({"pluginUuid":owner,"channelId":"feishu","connectionId":connection,
        "providerId":provider["id"],"model":"fixture","externalKey":external,"approvalPolicy":"never"})
    };
    call("channel/authorize", route("chat-group/topic"));
    call("channel/authorize", route("chat-p2p"));
    let incoming = event("topic-allowed", "group", Some("topic"), "fixture-bot");
    let bytes = incoming.to_string().into_bytes();
    let split = bytes.len() / 2;
    let header = |key: &str, value: &str| Header {
        key: key.into(),
        value: value.into(),
    };
    let mut first = frame(4, Value::Null);
    first.headers.extend([
        header("message_id", "split-event"),
        header("sum", "2"),
        header("seq", "0"),
    ]);
    first.payload = Some(bytes[..split].into());
    let mut second = first.clone();
    second.seq_id = 5;
    second.headers.last_mut().unwrap().value = "1".into();
    second.payload = Some(bytes[split..].into());
    assert_eq!(exchange(&socket, [second, first]).await["code"], 200);
    assert_eq!(exchange(&socket, [frame(6, incoming)]).await["code"], 200);
    assert_eq!(
        exchange(
            &socket,
            [frame(7, event("private-allowed", "p2p", None, ""))]
        )
        .await["code"],
        200
    );
    eventually(|| calls.lock().unwrap().replies.len() == 2).await;
    {
        let calls = calls.lock().unwrap();
        assert_eq!(calls.tokens, 1);
        assert_eq!(calls.models.len(), 2);
        assert!(
            calls
                .models
                .iter()
                .all(|request| request.get("tools").is_none())
        );
        assert!(
            calls
                .models
                .iter()
                .all(|request| !request.to_string().contains("@_user_1")
                    && !request.to_string().contains("fixture-secret")
                    && !request.to_string().contains("fixture-tenant"))
        );
        for (path, body) in &calls.replies {
            assert_eq!(body["msg_type"], "text");
            assert_eq!(
                serde_json::from_str::<Value>(body["content"].as_str().unwrap()).unwrap()["text"],
                "fixture reply"
            );
            if path.contains("topic-allowed") {
                assert_eq!(body["reply_in_thread"], true);
            } else {
                assert!(path.contains("private-allowed") && body.get("reply_in_thread").is_none());
            }
        }
    }
    call("channel/revoke", route("chat-group/topic"));
    assert_eq!(
        exchange(
            &socket,
            [frame(
                8,
                event("topic-revoked", "group", Some("topic"), "fixture-bot")
            )]
        )
        .await["code"],
        200
    );
    call("plugin/toggle", json!({"uuid":owner,"enabled":false}));
    eventually(|| store.request("channel/status", &json!({})).unwrap()["channels"] == json!([]))
        .await;
    assert_eq!(calls.lock().unwrap().models.len(), 2);
    store.stop();
    time::timeout(Duration::from_secs(5), worker)
        .await
        .unwrap()
        .unwrap();
    listener.abort();
    websocket_listener.abort();
}

fn event(id: &str, kind: &str, thread: Option<&str>, mentioned: &str) -> Value {
    let (text, mentions) = if mentioned.is_empty() {
        ("hello", json!([]))
    } else {
        (
            "@_user_1 hello",
            json!([{"key":"@_user_1","id":{"open_id":mentioned}}]),
        )
    };
    json!({"header":{"event_type":EVENT},"event":{
        "sender":{"sender_type":"user","sender_id":{"open_id":"person"}},
        "message":{"message_id":id,"chat_id":format!("chat-{kind}"),"chat_type":kind,
            "message_type":"text","thread_id":thread,"mentions":mentions,"content":json!({"text":text}).to_string()}
    }})
}

fn frame(seq_id: u64, body: Value) -> Frame {
    Frame {
        seq_id,
        log_id: 100 + seq_id,
        service: 42,
        method: 1,
        headers: vec![Header {
            key: "type".into(),
            value: "event".into(),
        }],
        payload: Some(body.to_string().into_bytes()),
        ..Frame::default()
    }
}

async fn exchange<const N: usize>(
    socket: &mpsc::UnboundedSender<Exchange>,
    frames: [Frame; N],
) -> Value {
    let (ack, response) = oneshot::channel();
    let last = frames.last().unwrap().seq_id;
    socket
        .send(Exchange {
            frames: frames.into(),
            ack,
        })
        .unwrap();
    let ack = time::timeout(Duration::from_secs(5), response)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ack.seq_id, last);
    assert_eq!(ack.log_id, 100 + last);
    assert_eq!(ack.service, 42);
    assert!(ack.header("biz_rt").is_some());
    serde_json::from_slice(ack.payload.as_deref().unwrap()).unwrap()
}

async fn eventually(mut predicate: impl FnMut() -> bool) {
    time::timeout(Duration::from_secs(8), async {
        while !predicate() {
            time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
}

async fn request(stream: TcpStream, calls: Arc<Mutex<Calls>>) {
    let mut stream = BufReader::new(stream);
    let mut line = String::new();
    stream.read_line(&mut line).await.unwrap();
    respond(stream, line, calls).await;
}

async fn respond(mut stream: BufReader<TcpStream>, line: String, calls: Arc<Mutex<Calls>>) {
    let mut authorized = false;
    let mut length = 0;
    loop {
        let mut header = String::new();
        if stream.read_line(&mut header).await.unwrap() == 0 || header == "\r\n" {
            break;
        }
        let lower = header.to_ascii_lowercase();
        if let Some(value) = lower.strip_prefix("content-length:") {
            length = value.trim().parse().unwrap();
        }
        authorized |= lower.trim() == "authorization: bearer fixture-tenant";
    }
    let mut payload = vec![0; length];
    stream.read_exact(&mut payload).await.unwrap();
    let body = serde_json::from_slice::<Value>(&payload).unwrap_or_default();
    let path = line.split_whitespace().nth(1).unwrap();
    let kind;
    let output = match path {
        "/open-apis/auth/v3/tenant_access_token/internal" => {
            assert_eq!(
                body,
                json!({"app_id":"fixture-app","app_secret":"fixture-secret"})
            );
            calls.lock().unwrap().tokens += 1;
            json!({"code":0,"tenant_access_token":"fixture-tenant","expire":7200})
        }
        "/open-apis/bot/v3/info" => {
            assert!(authorized);
            json!({"code":0,"bot":{"open_id":"fixture-bot"}})
        }
        "/callback/ws/endpoint" => {
            assert!(!authorized);
            assert_eq!(
                body,
                json!({"AppID":"fixture-app","AppSecret":"fixture-secret"})
            );
            json!({"code":0,"data":{"URL":"wss://msg-frontier.feishu.cn/socket?service_id=42&ticket=fixture-ticket","ClientConfig":{"PingInterval":2}}})
        }
        "/v1/chat/completions" => {
            calls.lock().unwrap().models.push(body);
            kind = "text/event-stream";
            let response = format!(
                "data: {}\n\ndata: [DONE]\n\n",
                json!({"choices":[{"delta":{"content":"fixture reply"},"finish_reason":"stop"}]})
            );
            write_response(&mut stream, kind, &response).await;
            return;
        }
        path if path.ends_with("/reply") => {
            assert!(authorized);
            calls.lock().unwrap().replies.push((path.into(), body));
            json!({"code":0})
        }
        _ => panic!("unexpected endpoint: {path}"),
    };
    write_response(&mut stream, "application/json", &output.to_string()).await;
}

async fn write_response(stream: &mut BufReader<TcpStream>, mime: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.get_mut().write_all(response.as_bytes()).await;
}

async fn websocket(
    stream: TcpStream,
    sockets: mpsc::UnboundedSender<mpsc::UnboundedSender<Exchange>>,
) {
    let mut ws = accept_hdr_async(stream, |request: &Request, response: Response| {
        assert_eq!(
            request.uri().query(),
            Some("service_id=42&ticket=fixture-ticket")
        );
        assert!(!request.headers().contains_key("authorization"));
        Ok(response)
    })
    .await
    .unwrap();
    let ping = Frame::decode(ws.next().await.unwrap().unwrap().into_data()).unwrap();
    assert_eq!(ping.method, 0);
    assert_eq!(ping.service, 42);
    assert_eq!(ping.header("type"), Some("ping"));
    let pong = Frame {
        service: 42,
        headers: vec![Header {
            key: "type".into(),
            value: "pong".into(),
        }],
        ..Frame::default()
    };
    ws.send(Message::binary(pong.encode_to_vec()))
        .await
        .unwrap();
    let (send, mut incoming) = mpsc::unbounded_channel::<Exchange>();
    sockets.send(send).unwrap();
    while let Some(exchange) = incoming.recv().await {
        for frame in exchange.frames {
            if ws
                .send(Message::binary(frame.encode_to_vec()))
                .await
                .is_err()
            {
                return;
            }
        }
        while let Some(Ok(Message::Binary(bytes))) = ws.next().await {
            let ack = Frame::decode(bytes).unwrap();
            if ack.method == 1 {
                let _ = exchange.ack.send(ack);
                break;
            }
        }
    }
}

#[test]
fn endpoint_validation_excludes_untrusted_hosts_and_fragment_bounds_hold() {
    assert!(endpoint("wss://msg-frontier.feishu.cn/ws/v2").is_ok());
    assert!(endpoint("wss://msg-frontier.larksuite.com/ws/v2").is_ok());
    assert!(endpoint("wss://msg-frontier.feishu.cn.attacker.example/ws").is_err());
    assert!(endpoint("wss://token@msg-frontier.feishu.cn/ws").is_err());
    let mut malformed = frame(9, Value::Null);
    malformed.headers.push(Header {
        key: "sum".into(),
        value: "10000".into(),
    });
    assert!(Fragments::default().assemble(&mut malformed).is_err());
}
