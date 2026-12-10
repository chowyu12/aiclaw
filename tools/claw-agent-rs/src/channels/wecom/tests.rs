use std::sync::{Arc, Mutex};

use aes::{
    Aes256,
    cipher::{Array, BlockCipherEncrypt, KeyInit},
};
use base64::prelude::*;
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
    downloads: Vec<String>,
}

#[tokio::test]
async fn streams_text_and_downloads_media_only_for_authorized_conversations() {
    let temp = tempfile::tempdir().unwrap();
    let db_path = temp.path().join("app.db");
    let attachment_root = temp.path().join("attachments");
    let runtime = Runtime::new(temp.path().join("agent"), Some(db_path.clone()))
        .with_attachment_root(attachment_root.clone())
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
    let media_base = format!("http://{}", model.local_addr().unwrap());
    let model_url = format!("{media_base}/v1");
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
            Some(&media_base),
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
    let media_callback = |req, id, text| {
        let mut frame = callback(req, id, true, text);
        let body = &mut frame["body"];
        let key = BASE64_STANDARD_NO_PAD.encode([7; 32]);
        body["msgtype"] = json!("mixed");
        body["mixed"] = json!({"msg_item":[
            {"msgtype":"text","text":{"content":text}},
            {"msgtype":"image","image":{
                "url":"https://ww-aibot-img-1258476243.cos.ap-guangzhou.myqcloud.com/image?ticket=img",
                "aeskey":key
            }}
        ]});
        body["quote"] = json!({"msgtype":"file","file":{
            "url":"https://work.weixin.qq.com/file?ticket=doc","aeskey":key
        }});
        frame
    };
    push.send(callback("req-register", "register", false, "hello"))
        .await
        .unwrap();
    push.send(media_callback(
        "req-register-group",
        "register-group",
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
    assert!(observed.lock().unwrap().downloads.is_empty());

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
    push.send(media_callback("req-room", "allowed-room", "group reply"))
        .await
        .unwrap();
    eventually(|| {
        let state = observed.lock().unwrap();
        state.replies.len() == 3 && state.model.len() == 2
    })
    .await;
    {
        let state = observed.lock().unwrap();
        assert_eq!(state.downloads, ["/image?ticket=img", "/file?ticket=doc"]);
        let request = state.model[1].to_string();
        assert!(request.contains("data:image/jpeg;base64,"));
        assert!(request.contains("（引用）[收到企业微信文件]"));
        assert!(request.contains("问候.txt"));
        assert!(!request.contains("ticket="));
        assert!(!request.contains(&BASE64_STANDARD_NO_PAD.encode([7; 32])));
        let tools = state.model[1]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["function"]["name"], "read_attachment");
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
    let sessions = bindings();
    let session = sessions
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["externalKey"] == "fixture-room")
        .unwrap()["sessionId"]
        .as_str()
        .unwrap();
    let files = crate::attachments::Store::new(attachment_root);
    let request = observed.lock().unwrap().model[1].to_string();
    let id = request
        .split_once("[attachment:")
        .unwrap()
        .1
        .split_once(']')
        .unwrap()
        .0;
    assert_eq!(
        files.original(session, id).unwrap(),
        ("问候.txt".into(), FILE_FIXTURE.to_vec())
    );
    assert!(files.original("unrelated-session", id).is_err());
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
    let path = line
        .strip_prefix("GET ")
        .and_then(|request| request.split_whitespace().next())
        .map(str::to_owned);
    assert!(path.is_some() || line.starts_with("POST /v1/chat/completions "));
    let mut length = 0usize;
    loop {
        line.clear();
        if stream.read_line(&mut line).await.unwrap_or_default() == 0 || line == "\r\n" {
            break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse().unwrap();
        }
        if path.is_some() {
            assert!(!line.to_ascii_lowercase().starts_with("authorization:"));
        }
    }
    if let Some(path) = path {
        observed.lock().unwrap().downloads.push(path.clone());
        send_media(&mut stream, &path).await;
        return;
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

const FILE_FIXTURE: &[u8] = b"enterprise confidential fixture";

pub(super) fn encrypt_fixture(bytes: &[u8]) -> Vec<u8> {
    let key = [7; 32];
    let mut previous = [7; 16];
    let cipher = Aes256::new(&Array::from(key));
    let mut bytes = bytes.to_vec();
    let padding = 32 - bytes.len() % 32;
    bytes.resize(bytes.len() + padding, padding as u8);
    for chunk in bytes.chunks_exact_mut(16) {
        let mut block = Array::try_from(&*chunk).unwrap();
        for (byte, previous) in block.iter_mut().zip(previous) {
            *byte ^= previous;
        }
        cipher.encrypt_block(&mut block);
        chunk.copy_from_slice(&block);
        previous.copy_from_slice(&block);
    }
    bytes
}

async fn send_media(stream: &mut BufReader<TcpStream>, path: &str) {
    let (bytes, disposition) = match path {
        "/image?ticket=img" => {
            let mut png = std::io::Cursor::new(Vec::new());
            image::DynamicImage::new_rgb8(1, 1)
                .write_to(&mut png, image::ImageFormat::Png)
                .unwrap();
            (png.into_inner(), "")
        }
        "/file?ticket=doc" => (
            FILE_FIXTURE.to_vec(),
            "Content-Disposition: attachment; filename*=UTF-8''%E9%97%AE%E5%80%99.txt\r\n",
        ),
        _ => panic!("unexpected media path {path}"),
    };
    let encrypted = encrypt_fixture(&bytes);
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n{disposition}Connection: close\r\n\r\n",
        encrypted.len()
    );
    stream.get_mut().write_all(head.as_bytes()).await.unwrap();
    stream.get_mut().write_all(&encrypted).await.unwrap();
}
