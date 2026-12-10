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
    downloads: Vec<String>,
    completed: usize,
}

#[tokio::test]
async fn wechat_registers_then_replies_once_and_honors_revocation() {
    let temp = tempfile::tempdir().unwrap();
    let db_path = temp.path().join("aiclaw.db");
    let attachment_root = temp.path().join("attachments").join("documents");
    let runtime = Runtime::new(temp.path().join("agent"), Some(db_path.clone()))
        .with_attachment_root(attachment_root.clone())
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
    let mut first = message(10, "register");
    first["item_list"]
        .as_array_mut()
        .unwrap()
        .push(image_item());
    fixture
        .lock()
        .unwrap()
        .batches
        .push_back(batch("first", [first]));
    let store = Store::new(db_path.clone());
    let worker_store = store.clone();
    let worker_runtime = runtime.clone();
    let events = fixture.clone();
    let worker = tokio::spawn(async move {
        worker_store
            .run_wechat_at(
                worker_runtime,
                Arc::new(move |event| {
                    if event["method"] == "turn/completed" {
                        events.lock().unwrap().completed += 1;
                    }
                }),
                Some(&endpoint),
            )
            .await;
    });
    let bindings = || call("channel/bindings", json!({}))["bindings"].clone();
    eventually(|| bindings().as_array().is_some_and(|rows| rows.len() == 1)).await;
    assert_eq!(bindings()[0]["externalKey"], "fixture-sender");
    assert_eq!(bindings()[0]["allowed"], false);
    assert!(fixture.lock().unwrap().model.is_empty());
    assert!(fixture.lock().unwrap().replies.is_empty());
    assert!(fixture.lock().unwrap().downloads.is_empty());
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
    call("channel/revoke", route.clone());
    let mut media_route = route.clone();
    media_route["model"] = json!("fixture-media");
    release_model.notify_one();
    eventually(|| fixture.lock().unwrap().completed == 3).await;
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

    call("channel/authorize", media_route);
    let mut with_media = message(14, "read the picture and file");
    with_media["item_list"].as_array_mut().unwrap().extend([
        image_item(),
        json!({"type":4,"file_item":{"file_name":"fixture.txt","media":{
            "encrypt_query_param":"file + &","aes_key":BASE64_STANDARD.encode([7;16])
        }}}),
    ]);
    fixture
        .lock()
        .unwrap()
        .batches
        .push_back(batch("fourth", [with_media]));
    eventually(|| fixture.lock().unwrap().replies.len() == 3).await;
    {
        let state = fixture.lock().unwrap();
        assert_eq!(
            state.downloads,
            [
                "/download?encrypted_query_param=image+%2B+%26",
                "/download?encrypted_query_param=file+%2B+%26"
            ]
        );
        let model = &state.model[3];
        assert!(model.to_string().contains("data:image/jpeg;base64,"));
        let tools = model["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["function"]["name"], "read_attachment");
        assert!(
            state.model[4]
                .to_string()
                .contains("encrypted document fixture")
        );
    }
    let documents = crate::attachments::Store::new(attachment_root);
    let listed = documents.list(&session, 0, 10).unwrap();
    assert_eq!(listed["total"], 1);
    let file = listed["attachments"][0]["id"].as_str().unwrap();
    assert_eq!(
        documents.original(&session, file).unwrap().1,
        b"encrypted document fixture"
    );
    assert!(documents.original("unrelated", file).is_err());

    // Reopening the store uses the same durable cursor and does not persist context tokens.
    let db = Connection::open(&db_path).unwrap();
    let bot = Bot::load(&store, &db, connection).unwrap().unwrap();
    assert_eq!(bot.cursor(&db, &bot.key()).unwrap(), "fourth");
    let receipts: i64 = db
        .query_row("SELECT COUNT(*) FROM rust_wechat_receipts", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(receipts, 5);
    assert!(
        !std::fs::read(&db_path)
            .unwrap()
            .windows(b"context-fixture-token".len())
            .any(|window| window == b"context-fixture-token")
    );
    let received_elsewhere = |id: u64, text: &str| {
        let mut incoming = message(id, text);
        incoming["from_user_id"] = json!("another-sender");
        incoming
    };
    fixture.lock().unwrap().batches.push_back(batch(
        "register-other",
        [received_elsewhere(15, "register another conversation")],
    ));
    eventually(|| bindings().as_array().is_some_and(|rows| rows.len() == 2)).await;
    let mut other_route = route;
    other_route["externalKey"] = json!("another-sender");
    call("channel/authorize", other_route);

    fixture
        .lock()
        .unwrap()
        .batches
        .push_back(batch("slow", [message(16, "held first")]));
    eventually(|| fixture.lock().unwrap().model.len() == 6).await;
    fixture.lock().unwrap().batches.push_back(batch(
        "later",
        [
            message(17, "later same sender"),
            received_elsewhere(18, "fast other sender"),
        ],
    ));
    eventually(|| fixture.lock().unwrap().replies.len() == 4).await;
    {
        let state = fixture.lock().unwrap();
        assert_eq!(state.model.len(), 7);
        assert_eq!(state.replies[3]["msg"]["to_user_id"], "another-sender");
        assert_eq!(
            state.replies[3]["msg"]["item_list"][0]["text_item"]["text"],
            "fast reply"
        );
    }
    release_model.notify_one();
    eventually(|| fixture.lock().unwrap().replies.len() == 6).await;
    {
        let state = fixture.lock().unwrap();
        assert_eq!(
            state.replies[4]["msg"]["item_list"][0]["text_item"]["text"],
            "first reply"
        );
        assert_eq!(
            state.replies[5]["msg"]["item_list"][0]["text_item"]["text"],
            "next reply"
        );
        assert_eq!(state.model.len(), 8);
    }

    fixture.lock().unwrap().batches.push_back(batch(
        "disable",
        [
            message(19, "hold on disable"),
            message(20, "skip after disable"),
        ],
    ));
    eventually(|| fixture.lock().unwrap().model.len() == 9).await;
    call("plugin/toggle", json!({"uuid":owner,"enabled":false}));
    eventually(|| fixture.lock().unwrap().completed == 8).await;
    eventually(|| store.request("channel/status", &json!({})).unwrap()["channels"] == json!([]))
        .await;
    {
        let state = fixture.lock().unwrap();
        assert_eq!(state.model.len(), 9);
        assert_eq!(state.replies.len(), 6);
    }
    release_model.notify_one();
    store.stop();
    time::timeout(Duration::from_secs(5), worker)
        .await
        .unwrap()
        .unwrap();
    server.abort();
}

fn image_item() -> Value {
    json!({"type":2,"image_item":{"media":{"encrypt_query_param":"image + &"}}})
}

async fn download(reader: &mut BufReader<TcpStream>, path: &str) {
    let bytes = if path.contains("=image+") {
        use image::ImageEncoder;
        let mut bytes = Vec::new();
        image::codecs::png::PngEncoder::new(&mut bytes)
            .write_image(&[24, 42, 84], 1, 1, image::ExtendedColorType::Rgb8)
            .unwrap();
        bytes
    } else {
        use aes::{
            Aes128,
            cipher::{Array, BlockCipherEncrypt, KeyInit},
        };
        let mut bytes = b"encrypted document fixture".to_vec();
        let padding = 16 - bytes.len() % 16;
        bytes.extend(std::iter::repeat_n(padding as u8, padding));
        let cipher = Aes128::new(&Array::from([7; 16]));
        for block in bytes.chunks_exact_mut(16) {
            let mut array = Array::try_from(&*block).unwrap();
            cipher.encrypt_block(&mut array);
            block.copy_from_slice(&array);
        }
        bytes
    };
    let header = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        bytes.len()
    );
    reader.get_mut().write_all(header.as_bytes()).await.unwrap();
    reader.get_mut().write_all(&bytes).await.unwrap();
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
    let path = first.split_whitespace().nth(1).unwrap();
    if path.starts_with("/download?") {
        assert!(!authorized && !auth_type && !uin);
        fixture.lock().unwrap().downloads.push(path.into());
        download(&mut reader, path).await;
        return;
    }
    let mut body = vec![0; length];
    if reader.read_exact(&mut body).await.is_err() {
        return;
    }
    let input: Value = serde_json::from_slice(&body).unwrap();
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
            assert!(matches!(
                input["ilink_user_id"].as_str(),
                Some("fixture-sender" | "another-sender")
            ));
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
            let current =
                input["messages"].as_array().unwrap().last().unwrap()["content"].to_string();
            let count = {
                let mut state = fixture.lock().unwrap();
                state.model.push(input);
                state.model.len()
            };
            model_started.send(count).unwrap();
            if count == 3 || current.contains("held first") || current.contains("hold on disable") {
                release.notified().await;
            }
            let choice = if count == 4 {
                let state = fixture.lock().unwrap();
                let input = state.model[3].to_string();
                let file = input
                    .split("[attachment:")
                    .nth(1)
                    .unwrap()
                    .split(']')
                    .next()
                    .unwrap();
                let args = json!({"attachmentId":file,"mode":"read"}).to_string();
                json!({"delta":{"tool_calls":[{"index":0,"id":"read-fixture","type":"function",
                    "function":{"name":"read_attachment","arguments":args}}]},"finish_reason":"tool_calls"})
            } else {
                let text = if current.contains("held first") {
                    "first reply"
                } else if current.contains("later same sender") {
                    "next reply"
                } else if current.contains("fast other sender") {
                    "fast reply"
                } else {
                    "reply from Rust"
                };
                json!({"delta":{"content":text},"finish_reason":"stop"})
            };
            (
                "text/event-stream",
                format!("data: {}\n\ndata: [DONE]\n\n", json!({"choices":[choice]})),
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
