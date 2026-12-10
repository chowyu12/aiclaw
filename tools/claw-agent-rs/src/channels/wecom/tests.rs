use std::sync::{Arc, Mutex};

use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::{Notify as Signal, mpsc},
};
use tokio_tungstenite::accept_async;

use super::*;

#[derive(Default)]
struct Observed {
    model: Vec<Value>,
    replies: Vec<Value>,
    heartbeats: usize,
}

#[tokio::test]
async fn subscribes_and_streams_cumulative_text_only_to_authorized_conversations() {
    let temp = tempfile::tempdir().unwrap();
    let db_path = temp.path().join("app.db");
    let runtime = Runtime::new(temp.path().join("agent"), Some(db_path.clone()))
        .with_desktop_mail()
        .with_desktop_channels()
        .unwrap();
    let rpc = |method: &str, params: Value| {
        let frame = json!({"jsonrpc":"2.0","id":1,"method":method,"params":params});
        let result = runtime
            .dispatch(frame.to_string().as_bytes())
            .response
            .unwrap();
        assert!(result["error"].is_null(), "{method}: {result}");
        result["result"].clone()
    };
    let observed = Arc::new(Mutex::new(Observed::default()));
    let finish = Arc::new(Signal::new());
    let (push, events) = mpsc::channel(16);

    let model = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let model_url = format!("http://{}/v1", model.local_addr().unwrap());
    let samples = observed.clone();
    let output = finish.clone();
    let model_task = tokio::spawn(async move {
        while let Ok((stream, _)) = model.accept().await {
            tokio::spawn(model_request(stream, samples.clone(), output.clone()));
        }
    });
    let ws = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}", ws.local_addr().unwrap());
    let server_events = observed.clone();
    let ws_task = tokio::spawn(async move {
        let (stream, _) = ws.accept().await.unwrap();
        websocket(stream, events, server_events).await;
    });

    let provider = rpc(
        "provider/create",
        json!({"name":"Fixture","type":"openai-compatible","enabled":true,
        "baseUrl":model_url,"apiKey":"fixture-model-key"}),
    );
    let owner = "5b2dd864-9c00-53ad-a5fa-54be53cd65bb";
    let connection = rpc(
        "channel/connectionCreate",
        json!({"pluginUuid":owner,"name":"Fixture"}),
    );
    let connection = connection["uuid"].as_str().unwrap();
    for (key, value) in [
        ("bot_id", "fixture-wecom"),
        ("bot_secret", "fixture-wecom-secret"),
    ] {
        rpc(
            "plugin/setConfig",
            json!({"uuid":owner,"connectionId":connection,"key":key,"value":value}),
        );
    }
    rpc("plugin/toggle", json!({"uuid":owner,"enabled":true}));
    let store = Store::new(db_path);
    let copy = store.clone();
    let runtime_worker = runtime.clone();
    let worker = tokio::spawn(async move {
        copy.run_wecom_at(
            runtime_worker,
            Arc::new(|_| {}),
            &endpoint,
            Duration::from_millis(250),
        )
        .await;
    });
    eventually(|| observed.lock().unwrap().heartbeats > 0).await;
    let callback = |req: &str, id: &str, group: bool, text: &str| {
        let mut body = json!({"aibotid":"fixture-wecom","msgid":id,"from":{"userid":"fixture-person"},
            "chattype":if group {"group"} else {"single"},
            "msgtype":"text","text":{"content":text},
            "quote":{"msgtype":"voice","voice":{"content":"quoted transcription"}}});
        if group {
            body["chatid"] = json!("fixture-room");
        }
        json!({"cmd":CALLBACK,"headers":{"req_id":req},"body":body})
    };
    push.send(callback("req-register", "register", false, "hello"))
        .await
        .unwrap();
    push.send(callback(
        "req-register-group",
        "register-group",
        true,
        "hello room",
    ))
    .await
    .unwrap();
    let bindings = || rpc("channel/bindings", json!({}))["bindings"].clone();
    eventually(|| bindings().as_array().is_some_and(|rows| rows.len() == 2)).await;
    assert!(
        bindings()
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["allowed"] == false)
    );
    assert!(observed.lock().unwrap().model.is_empty());
    assert!(observed.lock().unwrap().replies.is_empty());

    let credentials = |external| {
        json!({"pluginUuid":owner,"connectionId":connection,"channelId":"wecom",
        "externalKey":external,"providerId":provider["id"],"model":"fixture","approvalPolicy":"never"})
    };
    rpc("channel/authorize", credentials("fixture-person"));
    let approved = callback("req-stream", "stable-event", false, "approved message");
    push.send(approved.clone()).await.unwrap();
    eventually(|| observed.lock().unwrap().replies.len() == 1).await;
    {
        let first = &observed.lock().unwrap().replies[0];
        assert_eq!(first["cmd"], RESPOND);
        assert_eq!(first["headers"]["req_id"], "req-stream");
        assert_eq!(
            first["body"]["stream"],
            json!({"id":"stable-event","content":"first part","finish":false})
        );
    }
    // Retransmission of the same event receives no second model turn.
    push.send(approved).await.unwrap();
    finish.notify_one();
    eventually(|| observed.lock().unwrap().replies.len() == 2).await;
    {
        let state = observed.lock().unwrap();
        assert_eq!(
            state.replies[1]["body"]["stream"],
            json!({"id":"stable-event","content":"first part and second","finish":true})
        );
        assert_eq!(state.model.len(), 1);
        assert!(state.model[0].get("tools").is_none());
        let body = state.model[0].to_string();
        assert!(body.contains("quoted transcription"));
        assert!(!body.contains("fixture-wecom-secret"));
        assert!(!body.contains("req-stream"));
    }
    rpc("channel/revoke", credentials("fixture-person"));
    push.send(callback("req-revoked", "revoked", false, "ignored"))
        .await
        .unwrap();
    rpc("channel/authorize", credentials("fixture-room"));
    push.send(callback("req-room", "allowed-room", true, "group reply"))
        .await
        .unwrap();
    eventually(|| observed.lock().unwrap().replies.len() == 3).await;
    {
        let state = observed.lock().unwrap();
        assert_eq!(state.model.len(), 2);
        assert_eq!(state.replies[2]["headers"]["req_id"], "req-room");
        assert_eq!(
            state.replies[2]["body"]["stream"],
            json!({
                "id":"allowed-room","content":STREAM_PLACEHOLDER,"finish":false
            })
        );
    }
    finish.notify_one();
    eventually(|| observed.lock().unwrap().replies.len() == 4).await;
    assert_eq!(
        observed.lock().unwrap().replies[3]["body"]["stream"],
        json!({
            "id":"allowed-room","content":"room answer","finish":true
        })
    );
    rpc("plugin/toggle", json!({"uuid":owner,"enabled":false}));
    eventually(|| store.request("channel/status", &json!({})).unwrap()["channels"] == json!([]))
        .await;
    store.stop();
    time::timeout(Duration::from_secs(8), worker)
        .await
        .unwrap()
        .unwrap();
    ws_task.abort();
    model_task.abort();
}

async fn eventually(mut condition: impl FnMut() -> bool) {
    time::timeout(Duration::from_secs(9), async {
        while !condition() {
            time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("observed state");
}

async fn websocket(
    stream: TcpStream,
    mut events: mpsc::Receiver<Value>,
    observed: Arc<Mutex<Observed>>,
) {
    let mut ws = accept_async(stream).await.unwrap();
    let subscribe: Value =
        serde_json::from_str(&ws.next().await.unwrap().unwrap().into_text().unwrap()).unwrap();
    assert_eq!(subscribe["cmd"], SUBSCRIBE);
    assert_eq!(
        subscribe["body"],
        json!({"bot_id":"fixture-wecom","secret":"fixture-wecom-secret"})
    );
    let ack = json!({"headers":subscribe["headers"],"errcode":0});
    ws.send(Message::text(ack.to_string())).await.unwrap();
    loop {
        tokio::select! {
            callback=events.recv()=> {
                let Some(callback)=callback else { break; };
                if ws.send(Message::text(callback.to_string())).await.is_err() { break; }
            }
            frame=ws.next()=>{
                let Some(Ok(Message::Text(frame)))=frame else { break; };
                let frame:Value=serde_json::from_str(&frame).unwrap();
                let ack=json!({"headers":frame["headers"],"errcode":0});
                match frame["cmd"].as_str() {
                    Some("ping")=>observed.lock().unwrap().heartbeats+=1,
                    Some(RESPOND)=>observed.lock().unwrap().replies.push(frame),
                    command=>panic!("unexpected command {command:?}"),
                }
                if ws.send(Message::text(ack.to_string())).await.is_err() { break; }
            }
        }
    }
}

async fn model_request(stream: TcpStream, observed: Arc<Mutex<Observed>>, finish: Arc<Signal>) {
    let mut stream = BufReader::new(stream);
    let mut line = String::new();
    stream.read_line(&mut line).await.unwrap();
    assert!(line.starts_with("POST /v1/chat/completions "));
    let mut length = 0usize;
    loop {
        line.clear();
        if stream.read_line(&mut line).await.unwrap_or_default() == 0 || line == "\r\n" {
            break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse().unwrap();
        }
    }
    let mut buffer = vec![0; length];
    stream.read_exact(&mut buffer).await.unwrap();
    let index = {
        let mut state = observed.lock().unwrap();
        state.model.push(serde_json::from_slice(&buffer).unwrap());
        state.model.len()
    };
    let sample = |text: &str| {
        format!(
            "data: {}\n\n",
            json!({"choices":[{"delta":{"content":text}}]})
        )
    };
    let first = sample(if index == 1 {
        "first part"
    } else {
        "room answer"
    });
    let remaining = if index == 1 {
        sample(" and second")
    } else {
        String::new()
    } + "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        first.len() + remaining.len()
    );
    stream.get_mut().write_all(head.as_bytes()).await.unwrap();
    if index == 2 {
        finish.notified().await;
    }
    stream.get_mut().write_all(first.as_bytes()).await.unwrap();
    if index == 1 {
        finish.notified().await;
    }
    let _ = stream.get_mut().write_all(remaining.as_bytes()).await;
}
