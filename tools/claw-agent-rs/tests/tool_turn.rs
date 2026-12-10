use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    sync::{Arc, Mutex, mpsc},
    thread,
    time::Duration,
};

use aiclaw_app_server::runtime::{Dispatch, Runtime};
use serde_json::{Value, json};

#[tokio::test]
async fn chat_completions_executes_and_replays_tools() {
    run_tool_turn(Protocol::Chat).await;
}

#[tokio::test]
async fn responses_executes_and_replays_tools_with_scoped_reasoning() {
    run_tool_turn(Protocol::Responses).await;
}

#[tokio::test]
async fn anthropic_executes_and_replays_signed_tool_blocks() {
    run_tool_turn(Protocol::Anthropic).await;
}

#[tokio::test]
async fn gemini_executes_and_replays_tool_parts_with_optional_wire_ids() {
    run_tool_turn(Protocol::Gemini).await;
}

#[derive(Clone, Copy)]
enum Protocol {
    Chat,
    Responses,
    Anthropic,
    Gemini,
}

impl Protocol {
    fn configured_name(self) -> &'static str {
        match self {
            Self::Chat => "chat-completions",
            Self::Responses => "responses",
            Self::Anthropic => "anthropic-messages",
            Self::Gemini => "gemini",
        }
    }

    fn input(self, body: &Value) -> &Value {
        match self {
            Self::Chat | Self::Anthropic => &body["messages"],
            Self::Responses => &body["input"],
            Self::Gemini => &body["contents"],
        }
    }

    fn signature(self) -> Option<&'static str> {
        match self {
            Self::Chat => None,
            Self::Responses => Some("opaque"),
            Self::Anthropic => Some("claude-signature"),
            Self::Gemini => Some("gemini-signature"),
        }
    }
}

async fn run_tool_turn(protocol: Protocol) {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("project");
    let home = workspace.join("internal-state");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        workspace.join("note.txt"),
        "第一行\nhello from workspace\nthird\n",
    )
    .unwrap();
    std::fs::write(home.join("private.txt"), "private fixture value").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(home.join("private.txt"), workspace.join("alias.txt")).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let (bodies_tx, bodies_rx) = mpsc::channel();
    let fixture = thread::spawn(move || {
        for index in 0..4 {
            let (mut stream, _) = listener.accept().unwrap();
            let body = request_body(&stream);
            bodies_tx.send(body).unwrap();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            if index == 0 {
                send_tool_calls(&mut stream, protocol);
            } else {
                send_answer(&mut stream, protocol);
            }
        }
    });
    let runtime = Runtime::new(home.clone(), None);
    let session = dispatch(&runtime, "session/start", json!({
        "workdir":workspace, "model":{"model":"fixture","baseUrl":base_url,"apiProtocol":protocol.configured_name()}
    })).response.unwrap()["result"]["sessionId"].as_str().unwrap().to_owned();
    let events = Arc::new(Mutex::new(Vec::<Value>::new()));
    let record = events.clone();
    let record: Arc<dyn Fn(Value) + Send + Sync> =
        Arc::new(move |event| record.lock().unwrap().push(event));
    let first = dispatch(
        &runtime,
        "turn/start",
        json!({"sessionId":session,"text":"Inspect the workspace","timeZone":"Asia/Kathmandu"}),
    );
    assert!(first.response.unwrap()["error"].is_null());
    tokio::time::timeout(
        Duration::from_secs(5),
        first.pending.unwrap().run(record.clone()),
    )
    .await
    .unwrap();

    let initial = bodies_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    for (index, name) in ["current_time", "list_dir", "read_file"]
        .into_iter()
        .enumerate()
    {
        let tool = &initial["tools"][index];
        let declared = match protocol {
            Protocol::Chat => &tool["function"]["name"],
            Protocol::Responses | Protocol::Anthropic => &tool["name"],
            Protocol::Gemini => &initial["tools"][0]["functionDeclarations"][index]["name"],
        };
        assert_eq!(declared, name);
    }
    let follow = bodies_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_tool_outputs(protocol.input(&follow), protocol);
    if let Some(signature) = protocol.signature() {
        assert!(follow.to_string().contains(signature));
    }
    let history = dispatch(&runtime, "session/history", json!({"sessionId":session}))
        .response
        .unwrap();
    let items = history["result"]["items"].as_array().unwrap();
    let tool_items: Vec<_> = items
        .iter()
        .filter(|item| item["kind"] == "toolCall")
        .collect();
    assert_eq!(tool_items.len(), if cfg!(unix) { 5 } else { 4 });
    assert_eq!(tool_items[2]["toolName"], "read_file");
    assert_eq!(tool_items[3]["toolFailed"], true);
    assert_eq!(items.last().unwrap()["text"], "verified answer");
    {
        let events = events.lock().unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|event| event["method"] == "item/completed"
                    && event["params"]["item"]["kind"] == "toolCall")
                .count(),
            tool_items.len()
        );
        assert!(events.last().unwrap()["params"]["error"].is_null());
        let events = serde_json::to_string(&*events).unwrap();
        assert!(!events.contains("hidden fixture thought"));
        assert!(
            !protocol
                .signature()
                .is_some_and(|signature| events.contains(signature))
        );
    }

    let reopened = Runtime::new(home, None);
    let follow = dispatch(
        &reopened,
        "turn/start",
        json!({"sessionId":session,"text":"Follow up"}),
    );
    assert!(follow.response.unwrap()["error"].is_null());
    tokio::time::timeout(
        Duration::from_secs(5),
        follow.pending.unwrap().run(record.clone()),
    )
    .await
    .unwrap();
    let body = bodies_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_tool_outputs(protocol.input(&body), protocol);
    if let Some(signature) = protocol.signature() {
        assert!(body.to_string().contains(signature));
    }

    let changed = dispatch(
        &reopened,
        "session/configure",
        json!({"sessionId":session,"model":{
            "model":"replacement","baseUrl":base_url,"apiProtocol":protocol.configured_name()
        }}),
    )
    .response
    .unwrap();
    assert!(changed["error"].is_null(), "{changed}");
    let follow = dispatch(
        &reopened,
        "turn/start",
        json!({"sessionId":session,"text":"Continue with the new model"}),
    );
    assert!(follow.response.unwrap()["error"].is_null());
    tokio::time::timeout(Duration::from_secs(5), follow.pending.unwrap().run(record))
        .await
        .unwrap();
    let body = bodies_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_tool_outputs(protocol.input(&body), protocol);
    if let Some(signature) = protocol.signature() {
        assert!(!body.to_string().contains(signature));
    }
    assert!(!body.to_string().contains("hidden fixture thought"));
    fixture.join().unwrap();
}

fn assert_tool_outputs(elements: &Value, protocol: Protocol) {
    let elements = elements.as_array().unwrap();
    let results: Vec<_> = match protocol {
        Protocol::Responses => elements
            .iter()
            .filter(|item| item["type"] == "function_call_output")
            .map(|item| item["output"].as_str().unwrap())
            .collect(),
        Protocol::Chat => {
            let calls = elements
                .iter()
                .find(|item| item.get("tool_calls").is_some())
                .unwrap();
            assert_eq!(
                calls["tool_calls"][2]["function"]["arguments"],
                r#"{"path":"note.txt","offset":2,"limit":1}"#
            );
            elements
                .iter()
                .filter(|item| item["role"] == "tool")
                .map(|item| item["content"].as_str().unwrap())
                .collect()
        }
        Protocol::Anthropic => {
            let blocks: Vec<_> = elements
                .iter()
                .flat_map(|item| item["content"].as_array().into_iter().flatten())
                .collect();
            let calls: Vec<_> = blocks
                .iter()
                .filter(|block| block["type"] == "tool_use")
                .collect();
            assert_eq!(
                calls[2]["input"],
                json!({"path":"note.txt","offset":2,"limit":1})
            );
            let results: Vec<_> = blocks
                .into_iter()
                .filter(|block| block["type"] == "tool_result")
                .collect();
            assert_eq!(results[2]["tool_use_id"], "call_2");
            assert_eq!(results[3]["is_error"], true);
            results
                .iter()
                .map(|block| block["content"].as_str().unwrap())
                .collect()
        }
        Protocol::Gemini => {
            let parts: Vec<_> = elements
                .iter()
                .flat_map(|item| item["parts"].as_array().into_iter().flatten())
                .collect();
            let calls: Vec<_> = parts
                .iter()
                .filter_map(|part| part.get("functionCall"))
                .collect();
            assert_eq!(
                calls[2]["args"],
                json!({"path":"note.txt","offset":2,"limit":1})
            );
            assert!(calls[0].get("id").is_none());
            let results: Vec<_> = parts
                .into_iter()
                .filter_map(|part| part.get("functionResponse"))
                .collect();
            assert_eq!(results[0]["name"], "current_time");
            assert!(results[0].get("id").is_none());
            assert_eq!(results[2]["id"], "call_2");
            assert!(results[3]["response"]["error"].is_string());
            results
                .iter()
                .map(|result| {
                    result["response"]["result"]
                        .as_str()
                        .or_else(|| result["response"]["error"].as_str())
                        .unwrap()
                })
                .collect()
        }
    };
    assert!(results[0].contains("UTC+05:45"));
    assert!(results[1].contains("note.txt") && !results[1].contains("internal-state"));
    let read: Value = serde_json::from_str(results[2]).unwrap();
    assert_eq!(read["text"], "hello from workspace\n");
    assert_eq!(
        read["nextByteOffset"],
        "第一行\nhello from workspace\n".len()
    );
    assert!(results[3].starts_with("错误："));
    if cfg!(unix) {
        assert!(results[4].starts_with("错误："));
    }
    assert!(
        !results
            .iter()
            .any(|text| text.contains("private fixture value"))
    );
}

fn dispatch(runtime: &Runtime, method: &str, params: Value) -> Dispatch {
    runtime.dispatch(
        json!({"jsonrpc":"2.0","id":1,"method":method,"params":params})
            .to_string()
            .as_bytes(),
    )
}

fn request_body(stream: &TcpStream) -> Value {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut reader = BufReader::new(stream);
    let mut length = None;
    loop {
        let mut line = String::new();
        assert_ne!(reader.read_line(&mut line).unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = Some(value.trim().parse().unwrap());
        }
    }
    let mut bytes = vec![0; length.unwrap()];
    reader.read_exact(&mut bytes).unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

fn send_event(stream: &mut TcpStream, event: Value) {
    write!(stream, "data: {event}\n\n").unwrap();
}

fn send_answer(stream: &mut TcpStream, protocol: Protocol) {
    let events = match protocol {
        Protocol::Chat => vec![
            json!({"choices":[{"delta":{"content":"verified answer"},"finish_reason":"stop"}]}),
        ],
        Protocol::Responses => vec![
            json!({"type":"response.completed","response":{"status":"completed",
            "output":[{"type":"message","content":[{"type":"output_text","text":"verified answer"}]}]}}),
        ],
        Protocol::Anthropic => vec![
            json!({"type":"message_start"}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":"verified answer"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"}}),
            json!({"type":"message_stop"}),
        ],
        Protocol::Gemini => vec![
            json!({"candidates":[{"index":0,"content":{"parts":[{"text":"verified answer"}]},"finishReason":"STOP"}]}),
        ],
    };
    for event in events {
        send_event(stream, event);
    }
}

fn send_tool_calls(stream: &mut TcpStream, protocol: Protocol) {
    let mut calls = vec![
        ("current_time", "{}"),
        ("list_dir", "{}"),
        ("read_file", r#"{"path":"note.txt","offset":2,"limit":1}"#),
        ("read_file", r#"{"path":"internal-state/private.txt"}"#),
    ];
    if cfg!(unix) {
        calls.push(("read_file", r#"{"path":"alias.txt"}"#));
    }
    match protocol {
        Protocol::Responses => {
            let mut output = vec![
                json!({"type":"reasoning","id":"rs_fixture","summary":[],"encrypted_content":"opaque"}),
            ];
            output.extend(calls.into_iter().enumerate().map(|(index, (name, arguments))| json!({
                "type":"function_call","id":format!("fc_{index}"),"call_id":format!("call_{index}"),
                "name":name,"arguments":arguments,"status":"completed"
            })));
            send_event(
                stream,
                json!({"type":"response.completed","response":{"status":"completed","output":output}}),
            );
        }
        Protocol::Chat => {
            for (index, (name, arguments)) in calls.into_iter().enumerate() {
                let (first, rest) = arguments.split_at(1);
                send_event(
                    stream,
                    json!({"choices":[{"delta":{"tool_calls":[{"index":index,"type":"function","id":format!("call_{index}"),"function":{"name":name,"arguments":first}}]}}]}),
                );
                send_event(
                    stream,
                    json!({"choices":[{"delta":{"tool_calls":[{"index":index,"function":{"arguments":rest}}]}}]}),
                );
            }
            send_event(
                stream,
                json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
            );
            write!(stream, "data: [DONE]\n\n").unwrap();
        }
        Protocol::Anthropic => {
            send_event(stream, json!({"type":"message_start"}));
            send_event(
                stream,
                json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}),
            );
            send_event(
                stream,
                json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"hidden fixture thought"}}),
            );
            send_event(
                stream,
                json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"claude-signature"}}),
            );
            send_event(stream, json!({"type":"content_block_stop","index":0}));
            for (index, (name, args)) in calls.into_iter().enumerate() {
                let block = index + 1;
                send_event(
                    stream,
                    json!({"type":"content_block_start","index":block,"content_block":{"type":"tool_use","id":format!("call_{index}"),"name":name,"input":{}}}),
                );
                if args != "{}" {
                    let (first, rest) = args.split_at(1);
                    for part in [first, rest] {
                        send_event(
                            stream,
                            json!({"type":"content_block_delta","index":block,"delta":{"type":"input_json_delta","partial_json":part}}),
                        );
                    }
                }
                send_event(stream, json!({"type":"content_block_stop","index":block}));
            }
            send_event(
                stream,
                json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}),
            );
            send_event(stream, json!({"type":"message_stop"}));
        }
        Protocol::Gemini => {
            send_event(
                stream,
                json!({"candidates":[{"index":0,"content":{"parts":[{"thought":true,"text":"hidden fixture thought"}]}}]}),
            );
            for (index, (name, args)) in calls.into_iter().enumerate() {
                let args: Value = serde_json::from_str(args).unwrap();
                let part = if index == 0 {
                    json!({"functionCall":{"name":name},"thoughtSignature":"gemini-signature"})
                } else {
                    json!({"functionCall":{"id":format!("call_{index}"),"name":name,"args":args}})
                };
                send_event(
                    stream,
                    json!({"candidates":[{"index":0,"content":{"parts":[part]}}]}),
                );
            }
            send_event(
                stream,
                json!({"candidates":[{"index":0,"finishReason":"STOP"}]}),
            );
        }
    }
}
