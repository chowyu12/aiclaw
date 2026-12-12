use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};

use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::Notify,
    time,
};

use super::{Runtime, Store};

#[derive(Default)]
struct Fixture {
    updates: VecDeque<Value>,
    replies: Vec<Value>,
    model_requests: Vec<Value>,
    searches: usize,
    release_slow_topic: Arc<Notify>,
}

#[tokio::test]
async fn telegram_registers_external_chats_and_only_replies_while_allowed() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("aiclaw.db");
    std::fs::write(
        temp.path().join("memory.md"),
        "private desktop memory fixture",
    )
    .unwrap();
    let runtime = Runtime::new(temp.path().join("agent"), Some(path.clone()))
        .with_desktop_mail()
        .with_desktop_channels()
        .unwrap()
        .with_user_input();
    runtime.set_desktop_policy("bypass").unwrap();
    let call = |method: &str, params: Value| {
        let request = json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}).to_string();
        let frame = runtime.dispatch(request.as_bytes()).response.unwrap();
        assert!(frame["error"].is_null(), "{frame}");
        frame["result"].clone()
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let provider = call(
        "provider/create",
        json!({
            "name":"Telegram model fixture","type":"openai-compatible","enabled":true,
            "baseUrl":format!("{endpoint}/v1"),"apiKey":"fixture-provider-key",
        }),
    );
    let owner = "fa92674e-9103-55f4-892b-08e590d18975";
    let connection = call(
        "channel/connectionCreate",
        json!({"pluginUuid":owner,"name":"Fixture bot"}),
    );
    let connection = connection["uuid"].as_str().unwrap();
    call(
        "plugin/setConfig",
        json!({"uuid":owner,"connectionId":connection,"key":"bot_token","value":"123:fixture-bot-token"}),
    );
    call("plugin/toggle", json!({"uuid":owner,"enabled":true}));
    let fixture = Arc::new(Mutex::new(Fixture::default()));
    let received = fixture.clone();
    let server = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let received = received.clone();
            tokio::spawn(async move {
                request(stream, received).await;
            });
        }
    });
    let message = |id: i64, text: &str, mention: bool| {
        json!({"update_id":id,"message":{
            "message_id":id,"message_thread_id":19,"text":text,
            "from":{"id":42},"chat":{"id":-100,"type":"supergroup","title":"Fixture group"},
            "entities":if mention { json!([{"type":"mention","offset":3,"length":11}]) } else { json!([]) }
        }})
    };
    fixture.lock().unwrap().updates.extend([
        message(54, "untargeted", false),
        message(55, "😀 @sample_bot first", true),
    ]);
    let store = Store::new(path.clone());
    let worker_store = store.clone();
    let app = runtime.clone();
    let bot_endpoint = endpoint.clone();
    let worker = tokio::spawn(async move {
        worker_store
            .run_telegram_at(app, Arc::new(|_| {}), &bot_endpoint)
            .await;
    });
    let bindings = || call("channel/bindings", json!({}))["bindings"].clone();
    eventually(|| bindings().as_array().is_some_and(|rows| !rows.is_empty())).await;
    let registered = bindings();
    assert_eq!(registered.as_array().unwrap().len(), 1);
    assert_eq!(registered[0]["externalKey"], "-100/19");
    assert_eq!(registered[0]["allowed"], false);
    assert!(fixture.lock().unwrap().model_requests.is_empty());
    assert!(fixture.lock().unwrap().replies.is_empty());

    let key = json!({"pluginUuid":owner,"connectionId":connection,"channelId":"telegram",
        "externalKey":"-100/19","providerId":provider["id"],"model":"fixture","approvalPolicy":"bypass"});
    call("channel/authorize", key.clone());
    fixture.lock().unwrap().updates.extend([
        message(55, "😀 @sample_bot duplicate", true),
        message(56, "😀 @sample_bot tool response", true),
        message(57, "😀 @sample_bot allowed", true),
    ]);
    eventually(|| !fixture.lock().unwrap().replies.is_empty()).await;
    let session = bindings()[0]["sessionId"].as_str().unwrap().to_owned();
    assert!(session.starts_with("c_"));
    {
        let collected = fixture.lock().unwrap();
        assert_eq!(collected.model_requests.len(), 2);
        assert_eq!(
            collected.replies,
            vec![json!({"chat_id":-100,"message_thread_id":19,"text":"reply from Rust"})]
        );
        for model in &collected.model_requests {
            assert!(model.get("tools").is_none());
            let body = model.to_string();
            assert!(!body.contains("private desktop memory fixture"));
            assert!(!body.contains("fixture-bot-token"));
            assert!(!body.contains("duplicate"));
        }
        assert!(
            collected.model_requests[1]
                .to_string()
                .contains("😀  allowed")
        );
    }
    let second = call(
        "channel/connectionCreate",
        json!({"pluginUuid":owner,"name":"Duplicate bot"}),
    );
    let second = second["uuid"].as_str().unwrap();
    call(
        "plugin/setConfig",
        json!({"uuid":owner,"connectionId":second,
        "key":"bot_token","value":"123:fixture-bot-token"}),
    );
    eventually(|| {
        store.request("channel/status", &json!({})).unwrap()["channels"]
            .as_array()
            .is_some_and(|rows| {
                rows.iter()
                    .any(|row| row["connectionId"] == second && row["state"] == "failed")
            })
    })
    .await;
    let statuses = store.request("channel/status", &json!({})).unwrap();
    assert!(
        statuses["channels"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["connectionId"] == connection && row["state"] == "running")
    );
    assert!(!statuses.to_string().contains("fixture-bot-token"));

    let search = call(
        "search/create",
        json!({"provider":"tavily","baseUrl":endpoint,"apiKey":"fixture-search-key","enabled":true}),
    );
    fixture
        .lock()
        .unwrap()
        .updates
        .push_back(message(58, "😀 @sample_bot search", true));
    eventually(|| fixture.lock().unwrap().replies.len() == 2).await;
    {
        let collected = fixture.lock().unwrap();
        assert_eq!(collected.searches, 1);
        for model in &collected.model_requests[2..4] {
            let tools = model["tools"].as_array().unwrap();
            assert_eq!(tools.len(), 1);
            assert_eq!(tools[0]["function"]["name"], "web_search");
            assert!(!model.to_string().contains("fixture-search-key"));
        }
        assert!(
            collected.model_requests[3]
                .to_string()
                .contains("https://example.com/channel-fixture")
        );
        assert_eq!(collected.replies[1]["text"], "result from search");
    }
    call("search/update", json!({"id":search["id"],"enabled":false}));
    fixture
        .lock()
        .unwrap()
        .updates
        .push_back(message(59, "😀 @sample_bot delayed", true));
    eventually(|| fixture.lock().unwrap().model_requests.len() == 5).await;
    assert!(
        fixture.lock().unwrap().model_requests[4]
            .get("tools")
            .is_none()
    );
    call("channel/revoke", key.clone());
    eventually(|| {
        call("session/history", json!({"sessionId":session}))
            .to_string()
            .contains("delayed response")
    })
    .await;
    time::sleep(Duration::from_millis(190)).await;
    assert_eq!(fixture.lock().unwrap().replies.len(), 2);

    let other_topic = |id, text| {
        let mut update = message(id, text, true);
        update["message"]["message_thread_id"] = json!(20);
        update
    };
    fixture
        .lock()
        .unwrap()
        .updates
        .push_back(other_topic(60, "😀 @sample_bot register other topic"));
    eventually(|| bindings().as_array().unwrap().len() == 2).await;
    call("channel/authorize", key.clone());
    let mut other_key = key;
    other_key["externalKey"] = json!("-100/20");
    call("channel/authorize", other_key);
    fixture
        .lock()
        .unwrap()
        .updates
        .push_back(message(61, "😀 @sample_bot slow topic", true));
    eventually(|| fixture.lock().unwrap().model_requests.len() == 6).await;
    fixture.lock().unwrap().updates.extend([
        message(62, "😀 @sample_bot same topic follow-up", true),
        other_topic(63, "😀 @sample_bot fast topic"),
    ]);
    eventually(|| fixture.lock().unwrap().replies.len() == 3).await;
    {
        let state = fixture.lock().unwrap();
        assert_eq!(state.model_requests.len(), 7);
        assert_eq!(state.replies[2]["message_thread_id"], 20);
        assert_eq!(state.replies[2]["text"], "fast topic complete");
        state.release_slow_topic.notify_one();
    }
    eventually(|| fixture.lock().unwrap().replies.len() == 5).await;
    {
        let state = fixture.lock().unwrap();
        assert_eq!(state.model_requests.len(), 8);
        assert_eq!(state.replies[3]["text"], "slow topic complete");
        assert_eq!(state.replies[4]["text"], "same topic follow-up complete");
        assert_eq!(state.replies[3]["message_thread_id"], 19);
        assert_eq!(state.replies[4]["message_thread_id"], 19);
    }
    call("plugin/toggle", json!({"uuid":owner,"enabled":false}));
    eventually(|| store.request("channel/status", &json!({})).unwrap()["channels"] == json!([]))
        .await;
    let db = rusqlite::Connection::open(path).unwrap();
    let offset: i64 = db
        .query_row(
            "SELECT next_offset FROM rust_telegram_offsets WHERE connection_id=?1",
            [connection],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(offset, 64);
    store.stop();
    time::timeout(Duration::from_secs(5), worker)
        .await
        .unwrap()
        .unwrap();
    server.abort();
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

async fn request(stream: TcpStream, fixture: Arc<Mutex<Fixture>>) {
    let mut reader = BufReader::new(stream);
    let mut first = String::new();
    if reader.read_line(&mut first).await.unwrap_or(0) == 0 {
        return;
    }
    let mut length = 0;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await.unwrap_or(0) == 0 || line == "\r\n" {
            break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse::<usize>().unwrap();
        }
    }
    let mut data = vec![0; length];
    if reader.read_exact(&mut data).await.is_err() {
        return;
    }
    let input: Value = serde_json::from_slice(&data).unwrap_or(Value::Null);
    let method = first.split_whitespace().nth(1).unwrap();
    let (mime, output) = if method.ends_with("/getMe") {
        (
            "application/json",
            json!({"ok":true,"result":{"id":1,"username":"sample_bot","is_bot":true}}).to_string(),
        )
    } else if method.ends_with("/getUpdates") {
        let mut state = fixture.lock().unwrap();
        let count = state
            .updates
            .len()
            .min(input["limit"].as_u64().unwrap() as usize);
        let updates: Vec<_> = state.updates.drain(..count).collect();
        (
            "application/json",
            json!({"ok":true,"result":updates}).to_string(),
        )
    } else if method.ends_with("/sendMessage") {
        fixture.lock().unwrap().replies.push(input);
        (
            "application/json",
            json!({"ok":true,"result":{}}).to_string(),
        )
    } else if method == "/search" {
        assert_eq!(input["query"], "channel search fixture");
        assert_eq!(input["api_key"], "fixture-search-key");
        fixture.lock().unwrap().searches += 1;
        (
            "application/json",
            json!({"results":[{"title":"Fixture","url":"https://example.com/channel-fixture",
                "content":"Tool result fixture-search-key"}]})
            .to_string(),
        )
    } else if method == "/v1/chat/completions" {
        let latest = input["messages"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()
            .to_string();
        let (count, release) = {
            let mut state = fixture.lock().unwrap();
            state.model_requests.push(input);
            (state.model_requests.len(), state.release_slow_topic.clone())
        };
        let choice = if count == 1 {
            json!({"delta":{"tool_calls":[{"index":0,"id":"unexpected","type":"function",
                "function":{"name":"list_threads","arguments":"{}"}}]},"finish_reason":"tool_calls"})
        } else if count == 3 {
            json!({"delta":{"tool_calls":[{"index":0,"id":"search","type":"function",
                "function":{"name":"web_search","arguments":r#"{"query":"channel search fixture"}"#}}]},
                "finish_reason":"tool_calls"})
        } else {
            let text = if latest.contains("slow topic") {
                release.notified().await;
                "slow topic complete"
            } else if latest.contains("fast topic") {
                "fast topic complete"
            } else if latest.contains("same topic follow-up") {
                "same topic follow-up complete"
            } else {
                match count {
                    4 => "result from search",
                    5 => {
                        time::sleep(Duration::from_millis(600)).await;
                        "delayed response"
                    }
                    _ => "reply from Rust",
                }
            };
            json!({"delta":{"content":text},"finish_reason":"stop"})
        };
        (
            "text/event-stream",
            format!("data: {}\n\ndata: [DONE]\n\n", json!({"choices":[choice]})),
        )
    } else {
        panic!("unexpected fixture request: {method}");
    };
    let mut stream = reader.into_inner();
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{output}",
        output.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
}
