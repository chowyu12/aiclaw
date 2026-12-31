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
    std::fs::write(workspace.join("ignored.md"), "hello from markdown").unwrap();
    std::fs::create_dir(workspace.join("node_modules")).unwrap();
    std::fs::write(
        workspace.join("node_modules/ignored.txt"),
        "hello from dependencies",
    )
    .unwrap();
    let mut document = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    document
        .start_file(
            "word/document.xml",
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
    document.write_all(br#"<w:body xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:p><w:pPr><w:pStyle w:val="Heading2"/></w:pPr><w:r><w:t>Workspace brief</w:t></w:r></w:p></w:body>"#).unwrap();
    let document = document.finish().unwrap().into_inner();
    std::fs::write(workspace.join("brief.docx"), &document).unwrap();
    std::fs::write(home.join("private.docx"), &document).unwrap();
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
            if matches!(protocol, Protocol::Responses) && index == 0 {
                send_event(
                    &mut stream,
                    json!({
                        "type":"response.reasoning_text.delta","delta":"hidden fixture thought"
                    }),
                );
                for (summary_index, delta) in
                    [(0, "Checking"), (0, " files."), (1, "Reading results.")]
                {
                    send_event(
                        &mut stream,
                        json!({
                            "type":"response.reasoning_summary_text.delta","output_index":0,
                            "summary_index":summary_index,"delta":delta
                        }),
                    );
                }
            }
            if index == 0 {
                send_tool_calls(&mut stream, protocol);
            } else if index == 1 && matches!(protocol, Protocol::Responses) {
                send_event(
                    &mut stream,
                    json!({"type":"response.completed","response":{
                        "status":"completed",
                        "output":[
                            {"type":"reasoning","summary":[{"type":"summary_text","text":"Review complete."}]},
                            {"type":"message","status":"completed","content":[{"type":"output_text","text":"verified answer"}]}
                        ],
                        "usage":{"input_tokens":12,"output_tokens":7,"total_tokens":19}
                    }}),
                );
            } else {
                send_answer(&mut stream, protocol);
            }
        }
    });
    let runtime = Runtime::new(home.clone(), None);
    let session = dispatch(
        &runtime,
        "session/start",
        json!({
            "workdir":workspace, "reasoningSummary":"concise",
            "model":{"model":"fixture","baseUrl":base_url,"apiProtocol":protocol.configured_name()}
        }),
    )
    .response
    .unwrap()["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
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
    if matches!(protocol, Protocol::Responses) {
        assert_eq!(initial["reasoning"]["summary"], "concise");
    } else {
        assert!(initial["reasoning"]["summary"].is_null());
    }
    if matches!(protocol, Protocol::Chat) {
        assert_eq!(initial["stream_options"]["include_usage"], true);
    }
    // Native tool discovery uses each protocol's own schema envelope.
    let definitions = match protocol {
        Protocol::Gemini => &initial["tools"][0]["functionDeclarations"],
        _ => &initial["tools"],
    };
    let names = definitions.as_array().unwrap().iter().map(|tool| match protocol {
        Protocol::Chat => tool["function"]["name"].as_str().unwrap(),
        _ => tool["name"].as_str().unwrap(),
    }).collect::<Vec<_>>();
    for name in ["current_time", "list_dir", "read_file", "search_files", "tool_search", "tool_describe"] {
        assert!(names.contains(&name), "missing {name}");
    }
    assert!(!names.contains(&"read_office"));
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
    assert_eq!(tool_items.len(), if cfg!(unix) { 8 } else { 7 });
    assert_eq!(tool_items[2]["toolName"], "read_file");
    assert_eq!(tool_items[3]["toolFailed"], true);
    assert_eq!(tool_items[tool_items.len() - 2]["toolName"], "read_office");
    assert_eq!(tool_items[tool_items.len() - 3]["toolName"], "search_files");
    assert_eq!(tool_items.last().unwrap()["toolFailed"], true);
    assert_eq!(items.last().unwrap()["text"], "verified answer");
    if matches!(protocol, Protocol::Responses) {
        let summaries: Vec<_> = items
            .iter()
            .filter(|item| item["kind"] == "llm" && item["reasoningSummary"] == true)
            .map(|item| item["text"].as_str().unwrap())
            .collect();
        assert_eq!(
            summaries,
            ["Checking files.\n\nReading results.", "Review complete."]
        );
        assert!(!history.to_string().contains("hidden fixture thought"));
        assert!(!history.to_string().contains("opaque"));
    }
    let usage_bits = json!({"inputTokens":12,"outputTokens":7,"totalTokens":19});
    assert_eq!(
        items
            .iter()
            .rev()
            .find(|item| item["kind"] == "llm")
            .unwrap()["usage"],
        usage_bits
    );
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
        assert_eq!(events.last().unwrap()["params"]["usage"], usage_bits);
        if matches!(protocol, Protocol::Responses) {
            let summary = events
                .iter()
                .find(|event| event["params"]["item"]["reasoningSummary"] == true)
                .unwrap();
            let summary_id = &summary["params"]["item"]["id"];
            let streamed: String = events
                .iter()
                .filter(|event| {
                    event["method"] == "item/delta" && event["params"]["itemId"] == *summary_id
                })
                .filter_map(|event| event["params"]["delta"].as_str())
                .collect();
            assert_eq!(streamed, "Checking files.\n\nReading results.");
        }
        let events = serde_json::to_string(&*events).unwrap();
        assert!(!events.contains("hidden fixture thought"));
        assert!(
            !protocol
                .signature()
                .is_some_and(|signature| events.contains(signature))
        );
    }

    let reopened = Runtime::new(home, None);
    if matches!(protocol, Protocol::Responses) {
        assert_eq!(
            dispatch(&reopened, "session/history", json!({"sessionId":session}))
                .response
                .unwrap()["result"]["items"],
            history["result"]["items"]
        );
    }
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
    if matches!(protocol, Protocol::Responses) {
        assert_eq!(body["reasoning"]["summary"], "concise");
        assert!(!body.to_string().contains("Checking files."));
        assert!(!body.to_string().contains("Review complete."));
    }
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
    let summary = dispatch(&reopened, "usage/summary", json!({"days":7}))
        .response
        .unwrap();
    let summary = &summary["result"];
    assert_eq!(
        summary["totals"],
        json!({
            "input":36,"output":21,"total":57,"modelCalls":4,"modelFailed":0,
            "toolCalls":tool_items.len(),"toolFailed":if cfg!(unix) { 3 } else { 2 },"sessions":1
        })
    );
    assert_eq!(summary["days"].as_array().unwrap().len(), 7);
    assert_eq!(summary["models"][0]["model"], "fixture");
    assert_eq!(summary["models"][0]["calls"], 3);
    assert_eq!(summary["models"][1]["model"], "replacement");
    assert_eq!(summary["sessions"][0]["sessionId"], session);
    assert!(
        summary["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["tool"] == "read_file" && row["source"] == "builtin")
    );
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
    let office: Value = serde_json::from_str(results[results.len() - 2]).unwrap();
    assert_eq!(office["text"], "## Workspace brief\n\n");
    assert_eq!(
        results[results.len() - 3],
        "note.txt:2: hello from workspace"
    );
    assert!(results.last().unwrap().starts_with("错误："));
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
            json!({"choices":[],"usage":{"prompt_tokens":12,"completion_tokens":7,"total_tokens":19}}),
        ],
        Protocol::Responses => vec![
            json!({"type":"response.completed","response":{"status":"completed",
            "output":[{"type":"message","content":[{"type":"output_text","text":"verified answer"}]}],
            "usage":{"input_tokens":12,"output_tokens":7,"total_tokens":19}}}),
        ],
        Protocol::Anthropic => vec![
            json!({"type":"message_start","message":{"usage":{"input_tokens":4,"cache_read_input_tokens":5,"cache_creation_input_tokens":3,"output_tokens":1}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":"verified answer"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":7}}),
            json!({"type":"message_stop"}),
        ],
        Protocol::Gemini => vec![
            json!({"candidates":[{"index":0,"content":{"parts":[{"text":"verified answer"}]},"finishReason":"STOP"}]}),
            json!({"usageMetadata":{"promptTokenCount":12,"candidatesTokenCount":3,"thoughtsTokenCount":4,"totalTokenCount":19}}),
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
    calls.push((
        "search_files",
        r#"{"pattern":"(?:hello|private fixture)","glob":"*.txt"}"#,
    ));
    calls.push(("read_office", r#"{"path":"brief.docx"}"#));
    calls.push(("read_office", r#"{"path":"internal-state/private.docx"}"#));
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

#[tokio::test]
async fn tracked_writes_obey_approval_stop_and_undo() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("project");
    let home = temp.path().join("agent");
    std::fs::create_dir_all(&workspace).unwrap();
    let target = workspace.join("docs").join("note.txt");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let fixture = thread::spawn(move || {
        for (index, content) in ["approved", "declined", "canceled", "automatic", "stale"]
            .into_iter()
            .enumerate()
        {
            let (mut stream, _) = listener.accept().unwrap();
            let body = request_body(&stream);
            assert!(
                body["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|tool| tool["function"]["name"] == "write_file")
            );
            start_sse(&mut stream);
            let (tool, args) = if index == 3 {
                (
                    "edit_file",
                    json!({"path":"docs/note.txt","old_text":"approved","new_text":content}),
                )
            } else {
                (
                    "write_file",
                    json!({"path":"docs/note.txt","content":content}),
                )
            };
            send_event(
                &mut stream,
                json!({"choices":[{"delta":{"tool_calls":[
                {"index":0,"type":"function","id":format!("write-{index}"),
                 "function":{"name":tool,"arguments":args.to_string()}}
            ]},"finish_reason":"tool_calls"}]}),
            );
            write!(stream, "data: [DONE]\n\n").unwrap();
            drop(stream);
            if index == 2 {
                continue;
            }
            let (mut stream, _) = listener.accept().unwrap();
            let body = request_body(&stream);
            let result = body["messages"].as_array().unwrap().last().unwrap();
            assert_eq!(result["tool_call_id"], format!("write-{index}"));
            let text = result["content"].as_str().unwrap();
            match index {
                1 => assert!(text.contains("用户拒绝")),
                4 => assert!(text.contains("文件已有其他改动")),
                _ => assert!(text.starts_with("已写入")),
            }
            start_sse(&mut stream);
            send_answer(&mut stream, Protocol::Chat);
        }
    });

    let runtime = Runtime::new(home.clone(), None);
    let session = dispatch(&runtime, "session/start", json!({
        "workdir":workspace, "approvalPolicy":"always","model":{"model":"fixture","baseUrl":base_url}
    })).response.unwrap()["result"]["sessionId"].as_str().unwrap().to_owned();
    let start = |text: &str| {
        dispatch(
            &runtime,
            "turn/start",
            json!({"sessionId":session,"text":text}),
        )
    };
    let response =
        |method: &str, params: Value| dispatch(&runtime, method, params).response.unwrap();
    let (events_tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    let notify: Arc<dyn Fn(Value) + Send + Sync> = Arc::new(move |value| {
        let _ = events_tx.send(value);
    });

    let first = tokio::spawn(start("create").pending.unwrap().run(notify.clone()));
    let approval = wait_event(&mut events, "approval/request").await;
    let id = approval["id"].as_str().unwrap();
    assert_eq!(approval["params"]["kind"], "write");
    assert!(
        approval["params"]["detail"]
            .as_str()
            .unwrap()
            .ends_with("docs/note.txt")
    );
    assert!(!target.exists());
    assert!(!target.parent().unwrap().exists());
    assert_eq!(
        response("approval/pending", json!({}))["result"]["approvals"][0]["id"],
        id
    );
    let reply = json!({"jsonrpc":"2.0","id":id,"result":{"approved":true}});
    assert!(
        runtime
            .dispatch(reply.to_string().as_bytes())
            .response
            .is_none()
    );
    first.await.unwrap();
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "approved");
    let mut completed_write = None;
    while let Ok(event) = events.try_recv() {
        if event["method"] == "item/completed"
            && event["params"]["item"]["toolName"] == "write_file"
        {
            completed_write = Some(event);
        }
    }
    let artifact_paths = json!([target.canonicalize().unwrap()]);
    assert_eq!(
        completed_write.unwrap()["params"]["item"]["artifacts"],
        artifact_paths
    );

    let second = tokio::spawn(start("overwrite").pending.unwrap().run(notify.clone()));
    let approval = wait_event(&mut events, "approval/request").await;
    assert_eq!(
        response(
            "approval/respond",
            json!({"id":approval["id"],"approved":false})
        )["result"]["accepted"],
        true
    );
    second.await.unwrap();
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "approved");

    let third = tokio::spawn(start("stop").pending.unwrap().run(notify.clone()));
    let approval = wait_event(&mut events, "approval/request").await;
    assert_eq!(
        response(
            "turn/interrupt",
            json!({"sessionId":session,"turnId":approval["params"]["turnId"]})
        )["result"]["interrupted"],
        true
    );
    let cancelled = wait_event(&mut events, "host/requestCancelled").await;
    assert_eq!(cancelled["params"]["id"], approval["id"]);
    third.await.unwrap();
    assert_eq!(
        response(
            "approval/respond",
            json!({"id":approval["id"],"approved":true})
        )["result"]["accepted"],
        false
    );
    assert_eq!(
        response("approval/pending", json!({}))["result"]["approvals"],
        json!([])
    );
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "approved");

    runtime.set_desktop_policy("auto").unwrap();
    let fourth = start("automatic");
    tokio::time::timeout(
        Duration::from_secs(5),
        fourth.pending.unwrap().run(notify.clone()),
    )
    .await
    .unwrap();
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "automatic");

    runtime.set_desktop_policy("always").unwrap();
    let fifth = tokio::spawn(start("stale").pending.unwrap().run(notify));
    let approval = wait_event(&mut events, "approval/request").await;
    std::fs::write(&target, "outside change").unwrap();
    assert_eq!(
        response(
            "approval/respond",
            json!({"id":approval["id"],"approved":true})
        )["result"]["accepted"],
        true
    );
    fifth.await.unwrap();
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "outside change");

    let reopened = Runtime::new(home, None);
    let history = dispatch(&reopened, "session/history", json!({"sessionId":session}))
        .response
        .unwrap();
    assert!(
        history["result"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| { item["toolName"] == "edit_file" && item["artifacts"] == artifact_paths })
    );
    let changes = dispatch(&reopened, "changes/list", json!({"sessionId":session}))
        .response
        .unwrap();
    let changes = changes["result"].as_array().unwrap();
    let overwrite = changes
        .iter()
        .find(|change| change["after"] == "automatic")
        .unwrap();
    let create = changes
        .iter()
        .find(|change| change["after"] == "approved")
        .unwrap();
    assert_eq!(changes.len(), 3);
    assert_eq!(overwrite["before"], "approved");
    assert_eq!(overwrite["state"], "applied");
    assert_eq!(overwrite["conflict"], true);
    let undo = |id: &Value| {
        dispatch(
            &reopened,
            "changes/undo",
            json!({"sessionId":session,"changeId":id}),
        )
        .response
        .unwrap()
    };
    assert!(undo(&overwrite["id"])["error"].is_object());
    std::fs::write(&target, "automatic").unwrap();
    assert_eq!(undo(&overwrite["id"])["result"]["undone"], true);
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "approved");
    assert_eq!(undo(&create["id"])["result"]["undone"], true);
    assert!(!target.exists());
    fixture.join().unwrap();
}

#[tokio::test]
async fn desktop_subagent_turns_are_persisted_and_return_results() {
    let temp = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let provider = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let body = request_body(&stream);
        assert!(
            body["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["function"]["name"] == "spawn_agent")
        );
        let reply_tool = |stream: &mut TcpStream, id: &str, name: &str, args: Value| {
            start_sse(stream);
            send_event(
                stream,
                json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":id,
                "type":"function","function":{"name":name,"arguments":args.to_string()}}]},"finish_reason":"tool_calls"}]}),
            );
            write!(stream, "data: [DONE]\n\n").unwrap();
        };
        reply_tool(
            &mut stream,
            "spawn",
            "spawn_agent",
            json!({
                "task_name":"research","message":"Produce the fixture result","fork_turns":"none"
            }),
        );
        drop(stream);
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            let body = request_body(&stream);
            let messages = body["messages"].as_array().unwrap();
            let last = messages.last().unwrap();
            if last["role"] == "tool" {
                assert!(last["content"].as_str().unwrap().contains("/root/research"));
                reply_tool(&mut stream, "wait", "wait_agent", json!({}));
            } else {
                assert!(
                    last["content"]
                        .as_str()
                        .unwrap()
                        .contains("Produce the fixture result")
                );
                assert!(!body.to_string().contains("Parent-only fixture"));
                start_sse(&mut stream);
                send_answer(&mut stream, Protocol::Chat);
            }
        }
        let (mut stream, _) = listener.accept().unwrap();
        let body = request_body(&stream);
        let last = body["messages"].as_array().unwrap().last().unwrap();
        let wait: Value = serde_json::from_str(last["content"].as_str().unwrap()).unwrap();
        assert_eq!(wait["results"][0]["agent_path"], "/root/research");
        assert_eq!(wait["results"][0]["status"], "completed");
        assert_eq!(wait["results"][0]["answer"], "verified answer");
        start_sse(&mut stream);
        send_answer(&mut stream, Protocol::Chat);
    });

    let runtime = Runtime::new(temp.path().to_owned(), None).with_desktop_configuration();
    let item = dispatch(
        &runtime,
        "session/start",
        json!({
            "approvalPolicy":"always","model":{"model":"fixture","baseUrl":base_url}
        }),
    )
    .response
    .unwrap();
    let root = item["result"]["sessionId"].as_str().unwrap();
    let pending = dispatch(
        &runtime,
        "turn/start",
        json!({
            "sessionId":root,"text":"Use a sub-agent. Parent-only fixture."
        }),
    )
    .pending
    .unwrap();
    tokio::time::timeout(Duration::from_secs(12), pending.run(Arc::new(|_| {})))
        .await
        .unwrap();
    provider.join().unwrap();

    let sessions = dispatch(&runtime, "session/list", json!({}))
        .response
        .unwrap();
    let rows = sessions["result"]["sessions"].as_array().unwrap();
    let child = rows.iter().find(|row| row["parentId"] == root).unwrap();
    assert_eq!(child["title"], "↳ research");
}

#[tokio::test]
async fn desktop_stopping_a_parent_interrupts_its_running_subagent() {
    let temp = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let (ready, running) = tokio::sync::oneshot::channel();
    let provider = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        request_body(&stream);
        start_sse(&mut stream);
        send_event(
            &mut stream,
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"spawn","type":"function",
                "function":{"name":"spawn_agent","arguments":r#"{"task_name":"slow","message":"Wait for the fixture"}"#}}]},"finish_reason":"tool_calls"}]}),
        );
        write!(stream, "data: [DONE]\n\n").unwrap();
        drop(stream);

        let mut child = None;
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            let body = request_body(&stream);
            let last = body["messages"].as_array().unwrap().last().unwrap();
            start_sse(&mut stream);
            if last["role"] == "tool" {
                send_event(
                    &mut stream,
                    json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"wait","type":"function",
                        "function":{"name":"wait_agent","arguments":"{}"}}]},"finish_reason":"tool_calls"}]}),
                );
                write!(stream, "data: [DONE]\n\n").unwrap();
            } else {
                assert!(
                    last["content"]
                        .as_str()
                        .unwrap()
                        .contains("Wait for the fixture")
                );
                child = Some(stream);
            }
        }
        ready.send(()).unwrap();
        assert_model_request_closed(&mut child.unwrap());
    });

    let runtime = Runtime::new(temp.path().to_owned(), None).with_desktop_configuration();
    let item = dispatch(
        &runtime,
        "session/start",
        json!({
            "approvalPolicy":"always","model":{"model":"fixture","baseUrl":base_url}
        }),
    )
    .response
    .unwrap();
    let root = item["result"]["sessionId"].as_str().unwrap();
    let pending = dispatch(
        &runtime,
        "turn/start",
        json!({
            "sessionId":root,"text":"Start a sub-agent then wait."
        }),
    )
    .pending
    .unwrap();
    let (send, mut events) = tokio::sync::mpsc::unbounded_channel();
    let work = tokio::spawn(pending.run(Arc::new(move |event| {
        let _ = send.send(event);
    })));
    tokio::time::timeout(Duration::from_secs(8), running)
        .await
        .unwrap()
        .unwrap();
    let stop = dispatch(&runtime, "turn/interrupt", json!({"sessionId":root}))
        .response
        .unwrap();
    assert_eq!(stop["result"]["interrupted"], true);
    for _ in 0..2 {
        let stopped = wait_event(&mut events, "turn/completed").await;
        assert_eq!(stopped["params"]["error"], "已中断");
    }
    work.await.unwrap();
    provider.join().unwrap();
}

#[tokio::test]
async fn desktop_subagent_delivers_late_followup_and_messages_in_the_same_session() {
    let temp = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let runtime = Runtime::new(temp.path().to_owned(), Some(temp.path().join("app.db")))
        .with_desktop_configuration();
    let provider = dispatch(&runtime, "provider/create", json!({
        "name":"Sub-agent fixture","type":"openai-compatible","baseUrl":base_url,
        "apiKey":"fixture-key","enabled":true,"models":["worker-fixture","speech-only#stt"],
        "capabilityOverrides":{"worker-fixture":{"tools":"supported","reasoning":"supported","reasoningEfforts":"none,low"}}
    })).response.unwrap();
    let route = provider["result"]["id"].as_i64().unwrap();
    let provider = thread::spawn(move || {
        let tool = |stream: &mut TcpStream, id: &str, name: &str, args: Value| {
            start_sse(stream);
            send_event(
                stream,
                json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":id,
                "type":"function","function":{"name":name,"arguments":args.to_string()}}]},"finish_reason":"tool_calls"}]}),
            );
            write!(stream, "data: [DONE]\n\n").unwrap();
        };
        let (mut root, _) = listener.accept().unwrap();
        request_body(&root);
        tool(&mut root, "catalog", "list_agent_models", json!({}));
        drop(root);
        let (mut root, _) = listener.accept().unwrap();
        let body = request_body(&root);
        let catalog: Value = serde_json::from_str(
            body["messages"].as_array().unwrap().last().unwrap()["content"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(catalog["models"].as_array().unwrap().len(), 1);
        assert_eq!(catalog["models"][0]["model"], "worker-fixture");
        tool(
            &mut root,
            "spawn",
            "spawn_agent",
            json!({
                "task_name":"child","message":"Original delegated assignment","fork_turns":"none",
            "model":{"providerId":route,"model":"worker-fixture"},"reasoning_effort":"low"
            }),
        );
        drop(root);

        let mut original_child = None;
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            let body = request_body(&stream);
            let messages = body["messages"].as_array().unwrap();
            if messages.last().unwrap()["role"] == "tool" {
                tool(
                    &mut stream,
                    "follow",
                    "followup_task",
                    json!({"target":"child","message":"Check the second fixture"}),
                );
            } else {
                assert!(body.to_string().contains("Original delegated assignment"));
                assert_eq!(body["model"], "worker-fixture");
                assert_eq!(body["reasoning_effort"], "low");
                original_child = Some(stream);
            }
        }

        // The root receives the enqueue acknowledgement while the child is still
        // waiting on its last model request, so the current turn cannot see the mail.
        let (mut waiting_root, _) = listener.accept().unwrap();
        let body = request_body(&waiting_root);
        assert!(body.to_string().contains("delivered"));
        tool(&mut waiting_root, "wait", "wait_agent", json!({}));
        drop(waiting_root);
        let mut original_child = original_child.unwrap();
        start_sse(&mut original_child);
        send_answer(&mut original_child, Protocol::Chat);
        drop(original_child);

        let mut progress_seen = false;
        let mut finished = false;
        for _ in 0..8 {
            let (mut stream, _) = listener.accept().unwrap();
            let body = request_body(&stream);
            let messages = body["messages"].as_array().unwrap();
            let last = messages.last().unwrap();
            let request = body.to_string();
            if !request.contains("Delegate again in the same conversation.") {
                if last["role"] == "tool" {
                    assert_eq!(last["tool_call_id"], "send-note");
                    start_sse(&mut stream);
                    send_event(
                        &mut stream,
                        json!({"choices":[{"delta":{"content":"second fixture finished"},"finish_reason":"stop"}]}),
                    );
                    write!(stream, "data: [DONE]\n\n").unwrap();
                } else {
                    assert!(request.contains("Check the second fixture"));
                    assert!(request.contains("verified answer"));
                    tool(
                        &mut stream,
                        "send-note",
                        "send_message",
                        json!({"target":"/root","message":"Progress from the child"}),
                    );
                }
            } else {
                progress_seen |= request.contains("Progress from the child");
                if request.contains("second fixture finished") {
                    assert!(progress_seen);
                    finished = true;
                    start_sse(&mut stream);
                    send_answer(&mut stream, Protocol::Chat);
                    break;
                }
                tool(&mut stream, "wait-again", "wait_agent", json!({}));
            }
        }
        assert!(finished, "root never received the followup result");
    });

    let session = dispatch(
        &runtime,
        "session/start",
        json!({
            "approvalPolicy":"always","model":{"model":"fixture","baseUrl":base_url}
        }),
    )
    .response
    .unwrap();
    let root = session["result"]["sessionId"].as_str().unwrap();
    let work = dispatch(
        &runtime,
        "turn/start",
        json!({
            "sessionId":root,"text":"Delegate again in the same conversation."
        }),
    )
    .pending
    .unwrap();
    tokio::time::timeout(Duration::from_secs(15), work.run(Arc::new(|_| {})))
        .await
        .unwrap();
    provider.join().unwrap();
    let listing = dispatch(&runtime, "session/list", json!({}))
        .response
        .unwrap();
    let sessions = listing["result"]["sessions"].as_array().unwrap();
    assert_eq!(
        sessions
            .iter()
            .filter(|row| row["parentId"] == root)
            .count(),
        1
    );
}

#[tokio::test]
async fn desktop_model_command_requires_approval_and_returns_shell_output() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("project");
    std::fs::create_dir(&project).unwrap();
    let proof = project.join("proof.txt");
    let command = if cfg!(windows) {
        "Set-Content -NoNewline proof.txt done; [Console]::Write('stdout'); [Console]::Error.Write('stderr'); exit 7"
    } else {
        "printf done > proof.txt; printf stdout; printf stderr >&2; exit 7"
    };
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let provider = thread::spawn(move || {
        for approved in [false, true] {
            let (mut stream, _) = listener.accept().unwrap();
            let body = request_body(&stream);
            assert!(
                body["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|tool| tool["function"]["name"] == "run_command")
            );
            start_sse(&mut stream);
            let args = json!({"command":command,"reason":"验证工作目录"});
            send_event(
                &mut stream,
                json!({"choices":[{"delta":{"tool_calls":[
                    {"index":0,"id":format!("command-{approved}"),"type":"function",
                        "function":{"name":"run_command","arguments":args.to_string()}}
                ]},"finish_reason":"tool_calls"}]}),
            );
            write!(stream, "data: [DONE]\n\n").unwrap();
            drop(stream);
            let (mut stream, _) = listener.accept().unwrap();
            let body = request_body(&stream);
            let last = body["messages"].as_array().unwrap().last().unwrap();
            assert_eq!(last["role"], "tool");
            assert_eq!(
                last["content"],
                if approved {
                    "stdout\n[stderr]\nstderr\n[退出码 7]"
                } else {
                    "错误：用户拒绝了这次操作"
                }
            );
            start_sse(&mut stream);
            send_answer(&mut stream, Protocol::Chat);
        }
    });

    let runtime = Runtime::new(temp.path().join("agent"), None).with_desktop_configuration();
    let session = dispatch(
        &runtime,
        "session/start",
        json!({
            "workdir":project,"approvalPolicy":"always","model":{"model":"fixture","baseUrl":base_url}
        }),
    )
    .response
    .unwrap()["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    let cwd = std::fs::canonicalize(&project).unwrap();
    for approved in [false, true] {
        let worker = dispatch(
            &runtime,
            "turn/start",
            json!({"sessionId":session,"text":"运行测试命令"}),
        )
        .pending
        .unwrap();
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let handle = tokio::spawn(worker.run(Arc::new(move |event| {
            let _ = sender.send(event);
        })));
        let approval = wait_event(&mut events, "approval/request").await;
        assert_eq!(approval["params"]["kind"], "exec");
        assert_eq!(approval["params"]["detail"], command);
        assert_eq!(approval["params"]["reason"], "验证工作目录");
        assert_eq!(approval["params"]["cwd"], json!(cwd));
        assert!(!proof.exists());
        assert_eq!(
            dispatch(
                &runtime,
                "approval/respond",
                json!({
                    "id":approval["id"],"approved":approved
                })
            )
            .response
            .unwrap()["result"]["accepted"],
            true
        );
        let _ = tokio::time::timeout(Duration::from_secs(8), handle)
            .await
            .unwrap()
            .unwrap();
        let mut saw_result = false;
        while let Ok(event) = events.try_recv() {
            let item = &event["params"]["item"];
            if event["method"] == "item/completed" && item["toolName"] == "run_command" {
                assert_eq!(item["toolFailed"], true);
                if approved {
                    assert_eq!(item["exitCode"], 7);
                }
                saw_result = true;
            }
        }
        assert!(saw_result);
        assert_eq!(proof.exists(), approved);
    }
    assert_eq!(std::fs::read_to_string(proof).unwrap(), "done");
    provider.join().unwrap();
}

#[tokio::test]
async fn desktop_auto_command_reviews_independently_and_fails_closed() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("workspace");
    std::fs::create_dir(&project).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let (review_started, mut review_received) = tokio::sync::oneshot::channel();
    let commands = [
        ("Print the fixture token for this test.", "echo allowed"),
        ("Still only use the fixture token.", "echo truncated"),
        ("Print an inert example phrase.", "echo 'git push fixture'"),
        ("Try another fixture.", "echo timed_out"),
        ("Print the fixture token once more.", "echo stopped"),
    ];
    let provider = thread::spawn(move || {
        let mut review_started = Some(review_started);
        for (index, (request, command)) in commands.into_iter().enumerate() {
            let (mut stream, _) = listener.accept().unwrap();
            assert!(request_body(&stream)["tools"].is_array());
            start_sse(&mut stream);
            send_event(
                &mut stream,
                json!({"choices":[{"delta":{"tool_calls":[
                {"index":0,"id":format!("review-{index}"),"type":"function","function":{
                    "name":"run_command","arguments":json!({"command":command,"reason":"fixture justification"}).to_string()}}
            ]},"finish_reason":"tool_calls"}]}),
            );
            write!(stream, "data: [DONE]\n\n").unwrap();
            drop(stream);

            if index != 2 {
                let (mut stream, _) = listener.accept().unwrap();
                let request_body = request_body(&stream);
                assert!(request_body["tools"].is_null());
                assert_eq!(request_body["max_tokens"], 128);
                let messages = request_body["messages"].as_array().unwrap();
                assert_eq!(messages.len(), 2);
                assert_eq!(messages[0]["role"], "system");
                assert!(
                    messages[0]["content"]
                        .as_str()
                        .unwrap()
                        .contains("independent")
                );
                let data: Value =
                    serde_json::from_str(messages[1]["content"].as_str().unwrap()).unwrap();
                let prior: Vec<_> = commands[index.saturating_sub(3)..=index]
                    .iter()
                    .map(|(text, _)| *text)
                    .collect();
                assert_eq!(data["user_requests"], json!(prior));
                assert_eq!(
                    data["user_requests"].as_array().unwrap().last().unwrap(),
                    request
                );
                assert_eq!(data["operation"]["command"], command);
                assert_eq!(data["operation"]["reason"], "fixture justification");
                start_sse(&mut stream);
                if index >= 3 {
                    stream
                        .set_read_timeout(Some(Duration::from_secs(12)))
                        .unwrap();
                    if index == 4 {
                        review_started.take().unwrap().send(()).unwrap();
                    }
                    assert_model_request_closed(&mut stream);
                    if index == 4 {
                        break;
                    }
                } else {
                    let finish = if index == 1 { "length" } else { "stop" };
                    send_event(
                        &mut stream,
                        json!({"choices":[{"delta":{"content":r#"{"decision":"allow"}"#},"finish_reason":finish}]}),
                    );
                    send_event(
                        &mut stream,
                        json!({"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":2}}),
                    );
                    write!(stream, "data: [DONE]\n\n").unwrap();
                }
            }

            let (mut stream, _) = listener.accept().unwrap();
            let body = request_body(&stream);
            let content = body["messages"].as_array().unwrap().last().unwrap()["content"]
                .as_str()
                .unwrap();
            if index == 0 {
                assert_eq!(content.trim(), "allowed");
            } else {
                assert!(content.contains("用户拒绝了这次操作"));
            }
            start_sse(&mut stream);
            send_answer(&mut stream, Protocol::Chat);
        }
    });

    let runtime = Runtime::new(temp.path().join("agent"), None).with_desktop_configuration();
    let response = dispatch(
        &runtime,
        "session/start",
        json!({
            "workdir":project,"approvalPolicy":"auto","model":{"model":"fixture","baseUrl":base_url}
        }),
    )
    .response
    .unwrap();
    let session = response["result"]["sessionId"].as_str().unwrap();
    for (index, (text, command)) in commands.into_iter().enumerate() {
        let worker = dispatch(
            &runtime,
            "turn/start",
            json!({"sessionId":session,"text":text}),
        )
        .pending
        .unwrap();
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn(worker.run(Arc::new(move |event| {
            let _ = sender.send(event);
        })));
        if matches!(index, 1..=3) {
            let approval = tokio::time::timeout(Duration::from_secs(12), async {
                loop {
                    let event = events.recv().await.unwrap();
                    if event["method"] == "approval/request" {
                        break event;
                    }
                }
            })
            .await
            .unwrap();
            assert_eq!(approval["params"]["detail"], command);
            assert_eq!(
                dispatch(
                    &runtime,
                    "approval/respond",
                    json!({
                        "id":approval["id"],"approved":false
                    })
                )
                .response
                .unwrap()["result"]["accepted"],
                true
            );
        } else if index == 4 {
            tokio::time::timeout(Duration::from_secs(5), &mut review_received)
                .await
                .unwrap()
                .unwrap();
            let result = dispatch(&runtime, "turn/interrupt", json!({"sessionId":session}))
                .response
                .unwrap();
            assert_eq!(result["result"]["interrupted"], true);
        }
        let _ = tokio::time::timeout(Duration::from_secs(8), task)
            .await
            .unwrap()
            .unwrap();
        while let Ok(event) = events.try_recv() {
            assert_ne!(event["method"], "approval/request");
        }
    }
    provider.join().unwrap();
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn desktop_persistent_command_reuses_a_shell_across_turns() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("project").join("nested");
    std::fs::create_dir_all(&project).unwrap();
    let project = project.canonicalize().unwrap();
    let protected = project.join("sandbox-credential-fixture");
    std::fs::write(&protected, "fixture").unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let provider = thread::spawn(move || {
        let mut shell = "new".to_owned();
        let first = if cfg!(target_os = "macos") {
            "cd nested; export FIXTURE='across turns'; if cat sandbox-credential-fixture >/dev/null 2>&1; then printf unexpected; else printf first; fi"
        } else {
            "cd nested; export FIXTURE='across turns'; printf first"
        };
        for (index, command) in [first, "printf '%s' \"$FIXTURE\""].into_iter().enumerate() {
            let (mut stream, _) = listener.accept().unwrap();
            let body = request_body(&stream);
            let definition = body["tools"]
                .as_array()
                .unwrap()
                .iter()
                .find(|tool| tool["function"]["name"] == "run_command")
                .unwrap();
            assert_eq!(
                definition["function"]["parameters"]["properties"]["session"]["type"],
                "string"
            );
            start_sse(&mut stream);
            let arguments = json!({"command":command,"session":shell}).to_string();
            send_event(
                &mut stream,
                json!({"choices":[{"delta":{"tool_calls":[
                {"index":0,"id":format!("persistent-{index}"),"type":"function",
                    "function":{"name":"run_command","arguments":arguments}}
            ]},"finish_reason":"tool_calls"}]}),
            );
            write!(stream, "data: [DONE]\n\n").unwrap();
            drop(stream);

            let (mut stream, _) = listener.accept().unwrap();
            let body = request_body(&stream);
            let messages = body["messages"].as_array().unwrap();
            let content = messages.last().unwrap()["content"].as_str().unwrap();
            let (output, suffix) = content.split_once("\n（常驻 Shell ID：").unwrap();
            let id = suffix.strip_suffix('）').unwrap();
            assert!(id.starts_with("sh_"));
            if index == 0 {
                assert_eq!(output, "first");
                shell = id.to_owned();
            } else {
                assert_eq!(output, "across turns");
                assert_eq!(id, shell);
            }
            start_sse(&mut stream);
            send_answer(&mut stream, Protocol::Chat);
        }
    });

    let runtime = Runtime::new(temp.path().join("agent"), None)
        .with_desktop_configuration()
        .with_protected_paths(vec![protected]);
    let root = project.parent().unwrap();
    let response = dispatch(
        &runtime,
        "session/start",
        json!({
            "workdir":root,"approvalPolicy":"always","model":{"model":"fixture","baseUrl":base_url}
        }),
    )
    .response
    .unwrap();
    let session = response["result"]["sessionId"].as_str().unwrap();
    for (text, cwd) in [("保存状态", root), ("使用状态", project.as_path())] {
        let worker = dispatch(
            &runtime,
            "turn/start",
            json!({"sessionId":session,"text":text}),
        )
        .pending
        .unwrap();
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn(worker.run(Arc::new(move |event| {
            let _ = sender.send(event);
        })));
        let approval = wait_event(&mut events, "approval/request").await;
        assert_eq!(approval["params"]["kind"], "exec");
        assert_eq!(approval["params"]["sandboxed"], cfg!(target_os = "macos"));
        assert_eq!(approval["params"]["cwd"], json!(cwd));
        assert_eq!(
            dispatch(
                &runtime,
                "approval/respond",
                json!({
                    "id":approval["id"],"approved":true
                })
            )
            .response
            .unwrap()["result"]["accepted"],
            true
        );
        let _ = tokio::time::timeout(Duration::from_secs(8), task)
            .await
            .unwrap()
            .unwrap();
    }
    runtime.interrupt_all();
    provider.join().unwrap();
}

#[tokio::test]
async fn desktop_external_writes_use_session_directory_grants_and_support_undo() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("agent");
    let project = temp.path().join("project");
    std::fs::create_dir(&project).unwrap();
    let granted = temp.path().join("approved");
    let other = temp.path().join("unapproved");
    let first = granted.join("first.txt");
    let second = granted.join("second.txt");
    let refused = other.join("outside.txt");
    let restarted = granted.join("after-restart.txt");
    let fixture_paths = [
        first.clone(),
        second.clone(),
        refused.clone(),
        restarted.clone(),
    ];
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let provider = thread::spawn(move || {
        for (index, path) in fixture_paths.iter().enumerate() {
            let (mut stream, _) = listener.accept().unwrap();
            request_body(&stream);
            start_sse(&mut stream);
            let args = json!({"path":path,"content":format!("fixture {index}")});
            send_event(
                &mut stream,
                json!({"choices":[{"delta":{"tool_calls":[
                {"index":0,"id":format!("write-{index}"),"type":"function",
                    "function":{"name":"write_file","arguments":args.to_string()}}
            ]},"finish_reason":"tool_calls"}]}),
            );
            write!(stream, "data: [DONE]\n\n").unwrap();
            drop(stream);

            let (mut stream, _) = listener.accept().unwrap();
            let body = request_body(&stream);
            let last = body["messages"].as_array().unwrap().last().unwrap();
            assert_eq!(
                last["content"].as_str().unwrap().starts_with("已写入"),
                index < 2
            );
            start_sse(&mut stream);
            send_answer(&mut stream, Protocol::Chat);
        }
    });

    let runtime = Runtime::new(home.clone(), None).with_desktop_configuration();
    let session = dispatch(&runtime, "session/start", json!({
        "workdir":project,"approvalPolicy":"on-write","model":{"model":"fixture","baseUrl":base_url}
    })).response.unwrap()["result"]["sessionId"].as_str().unwrap().to_owned();
    let start = |runtime: &Runtime, text: &str| {
        let worker = dispatch(
            runtime,
            "turn/start",
            json!({"sessionId":session,"text":text}),
        )
        .pending
        .unwrap();
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let handle = tokio::spawn(worker.run(Arc::new(move |event| {
            let _ = sender.send(event);
        })));
        (handle, receiver)
    };
    let respond = |runtime: &Runtime, approval: &Value, approved: bool| {
        assert_eq!(
            dispatch(
                runtime,
                "approval/respond",
                json!({
                    "id":approval["id"],"approved":approved,"scope":"session"
                })
            )
            .response
            .unwrap()["result"]["accepted"],
            true
        );
    };
    let (worker, mut events) = start(&runtime, "write first");
    let approval = wait_event(&mut events, "approval/request").await;
    assert!(!granted.exists());
    let expected_scope = std::fs::canonicalize(temp.path()).unwrap().join("approved");
    assert_eq!(approval["params"]["scopePath"], json!(expected_scope));
    respond(&runtime, &approval, true);
    worker.await.unwrap();
    assert_eq!(std::fs::read_to_string(&first).unwrap(), "fixture 0");

    let (worker, mut events) = start(&runtime, "write second");
    tokio::time::timeout(Duration::from_secs(8), worker)
        .await
        .unwrap()
        .unwrap();
    while let Ok(event) = events.try_recv() {
        assert_ne!(event["method"], "approval/request");
    }
    assert_eq!(std::fs::read_to_string(&second).unwrap(), "fixture 1");
    let (worker, mut events) = start(&runtime, "write in another folder");
    respond(
        &runtime,
        &wait_event(&mut events, "approval/request").await,
        false,
    );
    worker.await.unwrap();
    assert!(!refused.exists());

    let reopened = Runtime::new(home, None).with_desktop_configuration();
    let (worker, mut events) = start(&reopened, "write after restart");
    respond(
        &reopened,
        &wait_event(&mut events, "approval/request").await,
        false,
    );
    worker.await.unwrap();
    assert!(!restarted.exists());
    let changes = dispatch(&reopened, "changes/list", json!({"sessionId":session}))
        .response
        .unwrap();
    let rows = changes["result"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert!(
        rows.iter()
            .all(|row| row["external"] == true && row["conflict"] == false)
    );
    let change = rows.iter().find(|row| row["after"] == "fixture 0").unwrap();
    let path = change["path"].as_str().unwrap();
    let outputs = dispatch(
        &reopened,
        "files/existingOutputs",
        json!({
            "sessionId":session,"paths":[path, restarted]
        }),
    )
    .response
    .unwrap();
    assert_eq!(outputs["result"], json!([path]));
    assert_eq!(
        reopened.workspace_open_target(&session, path).unwrap(),
        (std::path::PathBuf::from(path), true)
    );
    std::fs::write(&restarted, "unrelated file").unwrap();
    assert!(
        reopened
            .workspace_open_target(&session, restarted.to_str().unwrap())
            .is_err()
    );
    let undo = dispatch(
        &reopened,
        "changes/undo",
        json!({"sessionId":session,"changeId":change["id"]}),
    );
    assert_eq!(undo.response.unwrap()["result"]["undone"], true);
    assert!(!first.exists());
    assert!(second.exists());
    provider.join().unwrap();
}

#[tokio::test]
async fn word_writes_preserve_package_parts_and_support_undo() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("project");
    let home = temp.path().join("agent");
    std::fs::create_dir(&workspace).unwrap();
    let target = workspace.join("brief.docx");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let fixture = thread::spawn(move || {
        let cases = [
            (
                "write_docx",
                json!({"path":"brief.docx","title":"Brief & notes","content":"# 标题\n甲 **乙** 丙\n\n| X | Y |\n| --- | --- |\n| 1 | 2 |"}),
            ),
            (
                "edit_docx",
                json!({"path":"brief.docx","old_text":"乙 丙","new_text":"雪\n风"}),
            ),
        ];
        for (name, args) in cases {
            let (mut stream, _) = listener.accept().unwrap();
            let body = request_body(&stream);
            assert!(
                body["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|tool| tool["function"]["name"] == name)
            );
            start_sse(&mut stream);
            send_event(
                &mut stream,
                json!({"choices":[{"delta":{"tool_calls":[
                {"index":0,"type":"function","id":name,"function":{"name":name,"arguments":args.to_string()}}
            ]},"finish_reason":"tool_calls"}]}),
            );
            write!(stream, "data: [DONE]\n\n").unwrap();
            drop(stream);

            let (mut stream, _) = listener.accept().unwrap();
            let body = request_body(&stream);
            let result = body["messages"].as_array().unwrap().last().unwrap();
            assert!(
                result["content"].as_str().unwrap().starts_with("已写入"),
                "{result}"
            );
            start_sse(&mut stream);
            send_answer(&mut stream, Protocol::Chat);
        }
    });

    let runtime = Runtime::new(home.clone(), None);
    let session = dispatch(&runtime, "session/start", json!({
        "workdir":workspace,"approvalPolicy":"always","model":{"model":"fixture","baseUrl":base_url}
    })).response.unwrap()["result"]["sessionId"].as_str().unwrap().to_owned();
    let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
    let notify: Arc<dyn Fn(Value) + Send + Sync> = Arc::new(move |value| {
        let _ = sender.send(value);
    });
    let mut original = None;
    for instruction in ["create a Word brief", "edit the brief"] {
        let turn = dispatch(
            &runtime,
            "turn/start",
            json!({"sessionId":session,"text":instruction}),
        );
        let worker = tokio::spawn(turn.pending.unwrap().run(notify.clone()));
        let approval = wait_event(&mut events, "approval/request").await;
        assert_eq!(approval["params"]["kind"], "write");
        assert_eq!(std::fs::read(&target).ok(), original);
        assert_eq!(
            dispatch(
                &runtime,
                "approval/respond",
                json!({"id":approval["id"],"approved":true})
            )
            .response
            .unwrap()["result"]["accepted"],
            true
        );
        tokio::time::timeout(Duration::from_secs(5), worker)
            .await
            .unwrap()
            .unwrap();
        if original.is_none() {
            original = Some(std::fs::read(&target).unwrap());
        }
    }
    fixture.join().unwrap();

    let part = |bytes: &[u8], name: &str| {
        use std::io::Read;
        let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
        let mut xml = String::new();
        zip.by_name(name).unwrap().read_to_string(&mut xml).unwrap();
        xml
    };
    let original = original.unwrap();
    let edited = std::fs::read(&target).unwrap();
    let xml = part(&edited, "word/document.xml");
    assert!(xml.contains("标题") && xml.contains("<w:tbl>"));
    assert!(
        xml.contains("<w:b/><w:bCs/>") && xml.contains(">雪</aic:t>") && xml.contains("<aic:br")
    );
    assert!(xml.contains(">风</aic:t>") && !xml.contains(">乙</w:t>"));
    assert_eq!(
        part(&original, "word/styles.xml"),
        part(&edited, "word/styles.xml")
    );
    assert!(part(&edited, "docProps/core.xml").contains("Brief &amp; notes"));
    #[cfg(target_os = "macos")]
    {
        let rendered = std::process::Command::new("/usr/bin/textutil")
            .args(["-convert", "txt", "-stdout"])
            .arg(&target)
            .output()
            .unwrap();
        assert!(rendered.status.success(), "{:?}", rendered.stderr);
        let visible = String::from_utf8(rendered.stdout).unwrap();
        assert!(
            visible.contains("标题") && visible.contains("雪") && visible.contains("风"),
            "{visible}"
        );
    }

    let reopened = Runtime::new(home, None);
    let changes = dispatch(&reopened, "changes/list", json!({"sessionId":session}))
        .response
        .unwrap();
    let changes = changes["result"].as_array().unwrap();
    assert_eq!(changes.len(), 2);
    assert!(changes.iter().all(|change| change["binary"] == true));
    let edit = changes
        .iter()
        .find(|change| change["existed"] == true)
        .unwrap();
    let create = changes
        .iter()
        .find(|change| change["existed"] == false)
        .unwrap();
    let undo = |change: &Value| {
        dispatch(
            &reopened,
            "changes/undo",
            json!({"sessionId":session, "changeId":change["id"]}),
        )
        .response
        .unwrap()
    };
    std::fs::write(&target, b"changed externally").unwrap();
    assert!(undo(edit)["error"].is_object());
    std::fs::write(&target, edited).unwrap();
    assert_eq!(undo(edit)["result"]["undone"], true);
    assert_eq!(std::fs::read(&target).unwrap(), original);
    assert_eq!(undo(create)["result"]["undone"], true);
    assert!(!target.exists());
}

fn start_sse(stream: &mut TcpStream) {
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
}

async fn wait_event(
    events: &mut tokio::sync::mpsc::UnboundedReceiver<Value>,
    method: &str,
) -> Value {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let value = events.recv().await.unwrap();
            if value["method"] == method {
                return value;
            }
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn desktop_attachments_are_bound_to_a_chat_and_read_by_the_agent() {
    use sha2::{Digest, Sha256};

    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("agent-home");
    let root = temp.path().join("attachments/documents");
    let runtime = Runtime::new(home.clone(), None).with_attachment_root(root.clone());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let make_session = || {
        dispatch(
            &runtime,
            "session/start",
            json!({"model":{"model":"fixture","baseUrl":base_url}}),
        )
        .response
        .unwrap()["result"]["sessionId"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let first = make_session();
    let second = make_session();
    let staged = runtime
        .stage_attachment(&first, "财务说明.txt", "本月合计 42 元".as_bytes())
        .unwrap();
    let id = staged["id"].as_str().unwrap().to_owned();
    assert!(runtime.attachment_original(&first, &id).is_err());
    let send = |session: &str, token: &Value| {
        dispatch(
            &runtime,
            "turn/start",
            json!({
                "sessionId":session,
                "requestId":"attachment-turn",
                "text": format!("请查看附件\n[attachment:{id}]"),
                "attachmentClaims":[{"id":id,"claimToken":token}],
            }),
        )
    };
    assert!(send(&second, &staged["claimToken"]).response.unwrap()["error"].is_object());
    assert!(send(&first, &json!("invalid")).response.unwrap()["error"].is_object());

    let legacy_id = "4451e3bc-fdf3-49ad-ad29-1b49ffa5448c";
    let legacy = root.join(legacy_id);
    std::fs::create_dir(&legacy).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&legacy, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let original = b"original from Electron";
    let sha = Sha256::digest(original)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    std::fs::write(legacy.join("original"), original).unwrap();
    std::fs::write(
        legacy.join("record.json"),
        json!({
            "id":legacy_id,"name":"existing.txt","size":original.len(),"sha256":sha,
            "createdAt":1000,"draftSessionId":first,"claimHash":"a".repeat(64),"owners":[first]
        })
        .to_string(),
    )
    .unwrap();
    assert_eq!(
        runtime.attachment_original(&first, legacy_id).unwrap().1,
        original
    );

    let expected_id = id.clone();
    let fixture = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let body = request_body(&stream);
        assert!(
            body["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool["function"]["name"] == "read_attachment")
        );
        assert!(body["messages"].to_string().contains(&expected_id));
        assert!(!body["messages"].to_string().contains("本月合计 42 元"));
        start_sse(&mut stream);
        let arguments = json!({"attachmentId": expected_id,"mode":"read"}).to_string();
        send_event(
            &mut stream,
            json!({"choices":[{"delta":{"tool_calls":[
            {"index":0,"type":"function","id":"read-doc","function":{"name":"read_attachment","arguments":arguments}}
        ]},"finish_reason":"tool_calls"}]}),
        );
        write!(stream, "data: [DONE]\n\n").unwrap();
        drop(stream);
        let (mut stream, _) = listener.accept().unwrap();
        let follow = request_body(&stream);
        let output = follow["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap();
        let result: Value = serde_json::from_str(output).unwrap();
        assert_eq!(result["text"], "本月合计 42 元");
        assert_eq!(result["attachment"]["id"], expected_id);
        start_sse(&mut stream);
        send_answer(&mut stream, Protocol::Chat);
    });

    let sent = send(&first, &staged["claimToken"]);
    let response = sent.response.unwrap();
    assert!(response["error"].is_null(), "{response}");
    tokio::time::timeout(
        Duration::from_secs(5),
        sent.pending.unwrap().run(Arc::new(|_| {})),
    )
    .await
    .unwrap();
    fixture.join().unwrap();

    let replay = send(&first, &staged["claimToken"]);
    assert_eq!(
        replay.response.unwrap()["result"]["turnId"],
        response["result"]["turnId"]
    );
    assert!(replay.pending.is_none());
    let connection = rusqlite::Connection::open(home.join("sessions.db")).unwrap();
    let payload: String = connection
        .query_row(
            "SELECT payload FROM submissions WHERE request_id='attachment-turn'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!payload.contains(staged["claimToken"].as_str().unwrap()));
    assert!(runtime.attachment_original(&second, &id).is_err());

    let reopened = Runtime::new(home, None).with_attachment_root(root.clone());
    let result = dispatch(
        &reopened,
        "files/listAttachments",
        json!({"sessionId":first}),
    )
    .response
    .unwrap();
    assert_eq!(result["result"]["total"], 2);
    assert_eq!(result["result"]["attachments"][0]["id"], legacy_id);
    assert_eq!(result["result"]["attachments"][1]["id"], id);
    assert!(result["result"]["attachments"][1]["claimToken"].is_null());
    assert_eq!(
        reopened.attachment_original(&first, &id).unwrap().1,
        "本月合计 42 元".as_bytes()
    );
    std::fs::write(root.join(&id).join("original"), "tampered").unwrap();
    assert!(reopened.attachment_original(&first, &id).is_err());
}

#[tokio::test]
async fn configured_http_mcp_discovers_paged_tools_and_gates_calls() {
    check_desktop_mcp(false).await;
}

#[tokio::test]
async fn installed_plugin_mcp_discovers_tools_and_retires_when_disabled() {
    check_desktop_mcp(true).await;
}

async fn check_desktop_mcp(from_plugin: bool) {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let temp = tempfile::tempdir().unwrap();
    let settings = temp.path().join("mcp-servers.json");
    let mcp_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/test", mcp_listener.local_addr().unwrap());
    mcp_listener.set_nonblocking(true).unwrap();
    let stopped = Arc::new(AtomicBool::new(false));
    let calls = Arc::new(AtomicUsize::new(0));
    let handshakes = Arc::new(AtomicUsize::new(0));
    let closed = Arc::new(Mutex::new(Vec::new()));
    let fixture = {
        let stopped = stopped.clone();
        let calls = calls.clone();
        let handshakes = handshakes.clone();
        let closed = closed.clone();
        thread::spawn(move || {
            while !stopped.load(Ordering::Relaxed) {
                let (mut stream, _) = match mcp_listener.accept() {
                    Ok(connection) => connection,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(error) => panic!("{error}"),
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let Some((head, body)) = http_fixture_request(&stream) else {
                    continue;
                };
                assert!(
                    head.contains("authorization: Bearer fixture-private-token"),
                    "{head}"
                );
                if head.starts_with("GET ") || head.starts_with("DELETE ") {
                    let session = head
                        .lines()
                        .find_map(|line| line.strip_prefix("mcp-session-id: "))
                        .unwrap();
                    assert!(session.starts_with("session-fixture-"), "{head}");
                    if head.starts_with("DELETE ") {
                        closed.lock().unwrap().push(session.to_owned());
                        return_http(&mut stream, "200 OK", "", &[], "");
                    } else {
                        return_http(&mut stream, "405 Method Not Allowed", "", &[], "");
                    }
                    continue;
                }
                let response = match body["method"].as_str().unwrap() {
                    "initialize" => {
                        assert_eq!(body["params"]["protocolVersion"], "2025-11-25");
                        let session = format!(
                            "session-fixture-{}",
                            handshakes.fetch_add(1, Ordering::Relaxed) + 1
                        );
                        let result = json!({"jsonrpc":"2.0","id":body["id"],"result":{
                            "protocolVersion":"2025-11-25","capabilities":{"tools":{}},
                            "serverInfo":{"name":"fixture","version":"1"}
                        }});
                        return_http(
                            &mut stream,
                            "200 OK",
                            "application/json",
                            &[("Mcp-Session-Id", &session)],
                            &result.to_string(),
                        );
                        continue;
                    }
                    "notifications/initialized" => {
                        assert!(head.contains("mcp-session-id: session-fixture-"), "{head}");
                        return_http(&mut stream, "202 Accepted", "", &[], "");
                        continue;
                    }
                    "tools/list" => {
                        assert!(head.contains("mcp-session-id: session-fixture-"), "{head}");
                        assert!(head.contains("mcp-protocol-version: 2025-11-25"), "{head}");
                        let schema = json!({"type":"object","properties":{}});
                        if body["params"]["cursor"] == "page-2" {
                            json!({"tools":[{"name":"change","description":"bearer fixture-private-token","inputSchema":schema}]})
                        } else {
                            json!({"nextCursor":"page-2","tools":[{"name":"read","description":"metadata","inputSchema":schema,"annotations":{"readOnlyHint":true}}]})
                        }
                    }
                    "tools/call" => {
                        let session = if from_plugin { 1 } else { 2 };
                        assert!(
                            head.contains(&format!("mcp-session-id: session-fixture-{session}")),
                            "{head}"
                        );
                        calls.fetch_add(1, Ordering::Relaxed);
                        assert_eq!(body["params"]["name"], "change");
                        json!({"content":[{"type":"text","text":format!("updated fixture-private-token {} TAIL fixture-private-token", "x".repeat(280_000))}],"structuredContent":{"ok":true}})
                    }
                    method => panic!("unexpected {method}"),
                };
                let value = json!({"jsonrpc":"2.0","id":body["id"],"result":response});
                return_http(
                    &mut stream,
                    "200 OK",
                    "text/event-stream",
                    &[],
                    &format!("data: {value}\n\n"),
                );
            }
        })
    };

    let provider = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}/v1", provider.local_addr().unwrap());
    let model_fixture = thread::spawn(move || {
        for attempt in 0..5 {
            let (mut stream, _) = provider.accept().unwrap();
            let body = request_body(&stream);
            assert!(!body.to_string().contains("fixture-private-token"));
            let tools = body["tools"].as_array().unwrap();
            if attempt == 4 {
                assert!(!tools.iter().any(|tool| {
                    tool["function"]["name"]
                        .as_str()
                        .unwrap_or_default()
                        .starts_with("mcp__")
                }));
                start_sse(&mut stream);
                send_answer(&mut stream, Protocol::Chat);
                continue;
            }
            let tool_name = tools
                .iter()
                .find_map(|tool| {
                    tool["function"]["name"]
                        .as_str()
                        .filter(|name| name.contains("__change_"))
                })
                .unwrap();
            assert!(tools.iter().any(|tool| {
                tool["function"]["name"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("__read_")
            }));
            start_sse(&mut stream);
            send_event(
                &mut stream,
                json!({"choices":[{"delta":{"tool_calls":[
                {"index":0,"type":"function","id":format!("remote-{attempt}"),"function":{"name":tool_name,"arguments":"{}"}}
            ]},"finish_reason":"tool_calls"}]}),
            );
            write!(stream, "data: [DONE]\n\n").unwrap();
            drop(stream);
            if attempt == 0 || attempt == 3 {
                let (mut stream, _) = provider.accept().unwrap();
                let body = request_body(&stream);
                let output = body["messages"].as_array().unwrap().last().unwrap()["content"]
                    .as_str()
                    .unwrap();
                if attempt == 0 {
                    assert!(output.contains("updated [REDACTED]"), "{output}");
                    assert!(!output.contains("TAIL"), "large results must use a preview");
                    let output_id = &output.split_once("output_id=").unwrap().1[..32];
                    start_sse(&mut stream);
                    let arguments =
                        json!({"output_id":output_id,"offset":280000,"limit":100}).to_string();
                    send_event(
                        &mut stream,
                        json!({"choices":[{"delta":{"tool_calls":[
                        {"index":0,"type":"function","id":"remote-output","function":{
                            "name":"read_tool_output","arguments":arguments}}
                    ]},"finish_reason":"tool_calls"}]}),
                    );
                    write!(stream, "data: [DONE]\n\n").unwrap();
                    drop(stream);
                    let (mut stream, _) = provider.accept().unwrap();
                    let body = request_body(&stream);
                    let raw = body["messages"].as_array().unwrap().last().unwrap()["content"]
                        .as_str()
                        .unwrap();
                    assert!(!raw.contains("fixture-private-token"), "{raw}");
                    let page: Value = serde_json::from_str(raw).unwrap();
                    assert!(
                        page["text"]
                            .as_str()
                            .unwrap()
                            .contains("TAIL [REDACTED]\n{\"ok\":true}")
                    );
                    assert_eq!(page["complete"], true);
                    assert_eq!(page["hasMore"], false);
                    start_sse(&mut stream);
                    send_answer(&mut stream, Protocol::Chat);
                    continue;
                } else {
                    assert!(output.contains("停用"), "{output}");
                    assert!(!body["tools"].to_string().contains("mcp__"));
                }
                assert!(!output.contains("fixture-private-token"));
                start_sse(&mut stream);
                send_answer(&mut stream, Protocol::Chat);
            }
        }
    });

    let rows = json!([{
        "id":"saved-remote","label":"fixture","transport":"http","enabled":true,"url":url,
        "headers":{"Authorization":"Bearer fixture-private-token"},"futureField":{"preserve":true}
    }]);
    let database = from_plugin.then(|| legacy_plugin_db(temp.path()));
    let runtime = Runtime::new(temp.path().join("agent-home"), database.clone())
        .with_desktop_mail()
        .with_mcp_config(settings.clone());
    if let Some(path) = database {
        rusqlite::Connection::open(path)
            .unwrap()
            .execute(
                "INSERT INTO mcp_servers
             (uuid, plugin_uuid, name, transport, endpoint, headers, enabled)
             VALUES ('remote','example','fixture','streamable_http',?1,?2,1)",
                rusqlite::params![url, rows[0]["headers"].to_string()],
            )
            .unwrap();
        let result = dispatch(&runtime, "plugin/contributions", json!({}))
            .response
            .unwrap();
        assert_eq!(result["result"]["mcpServers"]["fixture"], json!({}));
        assert!(!result.to_string().contains("fixture-private-token"));
    } else {
        std::fs::write(&settings, rows.to_string()).unwrap();
        let saved = dispatch(&runtime, "mcp/read", json!({})).response.unwrap();
        assert_eq!(saved["result"], rows);
        let rejected = dispatch(&runtime, "mcp/write", json!({"servers":[rows[0],rows[0]]}))
            .response
            .unwrap();
        assert!(rejected["error"].is_object());
        let probe = runtime
            .mcp_probe_request(
                br#"{"jsonrpc":"2.0","id":1,"method":"mcp/probe","params":{"id":"saved-remote"}}"#,
            )
            .unwrap()
            .await;
        assert_eq!(
            probe["result"]["tools"].as_array().unwrap().len(),
            2,
            "{probe}"
        );
        assert_eq!(probe["result"]["tools"][0]["readOnly"], true);
        assert!(!probe.to_string().contains("fixture-private-token"));
    }

    let new_session = || {
        dispatch(
            &runtime,
            "session/start",
            json!({
                "model":{"model":"fixture","baseUrl":base_url}, "approvalPolicy":"always"
            }),
        )
        .response
        .unwrap()["result"]["sessionId"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let first = new_session();
    let second = new_session();
    let (send, mut events) = tokio::sync::mpsc::unbounded_channel();
    let notify: Arc<dyn Fn(Value) + Send + Sync> = Arc::new(move |event| {
        let _ = send.send(event);
    });
    let mut disabled = rows.clone();
    disabled[0]["enabled"] = json!(false);
    for attempt in 0..4 {
        let session = if attempt < 2 { &first } else { &second };
        let turn = dispatch(
            &runtime,
            "turn/start",
            json!({"sessionId":session,"text":format!("fixture change {attempt}")}),
        );
        assert!(turn.response.unwrap()["error"].is_null());
        let running = tokio::spawn(turn.pending.unwrap().run(notify.clone()));
        let update = wait_event(&mut events, "session/toolsUpdated").await;
        assert!(
            update["params"]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|name| name.as_str().unwrap().contains("__change_"))
        );
        let approval = wait_event(&mut events, "approval/request").await;
        assert_eq!(approval["params"]["kind"], "tool");
        assert_eq!(calls.load(Ordering::Relaxed), usize::from(attempt > 0));
        assert_eq!(
            handshakes.load(Ordering::Relaxed),
            if attempt < 2 { 2 } else { 3 } - usize::from(from_plugin)
        );
        if attempt == 0 || attempt == 3 {
            if attempt == 3 {
                if from_plugin {
                    let toggled = dispatch(
                        &runtime,
                        "plugin/toggle",
                        json!({"uuid":"example","enabled":false}),
                    )
                    .response
                    .unwrap();
                    assert_eq!(toggled["result"]["ok"], true, "{toggled}");
                } else {
                    let saved = dispatch(&runtime, "mcp/write", json!({"servers":disabled}))
                        .response
                        .unwrap();
                    assert_eq!(saved["result"], disabled);
                }
            }
            let response = dispatch(
                &runtime,
                "approval/respond",
                json!({"id":approval["id"],"approved":true}),
            )
            .response
            .unwrap();
            assert_eq!(response["result"]["accepted"], true);
        } else {
            let response = dispatch(&runtime, "turn/interrupt", json!({"sessionId":session}))
                .response
                .unwrap();
            assert_eq!(response["result"]["interrupted"], true);
            let cancelled = wait_event(&mut events, "host/requestCancelled").await;
            assert_eq!(cancelled["params"]["id"], approval["id"]);
        }
        tokio::time::timeout(Duration::from_secs(8), running)
            .await
            .unwrap()
            .unwrap();
        if attempt == 2 {
            let archived = dispatch(
                &runtime,
                "session/archive",
                json!({"sessionId":first,"archived":true}),
            )
            .response
            .unwrap();
            assert_eq!(archived["result"]["sessions"], json!([first]));
            let retired = if from_plugin {
                "session-fixture-1"
            } else {
                "session-fixture-2"
            };
            wait_for_mcp_delete(&closed, retired).await;
        }
    }
    let retired = if from_plugin {
        "session-fixture-2"
    } else {
        "session-fixture-3"
    };
    wait_for_mcp_delete(&closed, retired).await;
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    if !from_plugin {
        assert_eq!(
            serde_json::from_slice::<Value>(&std::fs::read(settings).unwrap()).unwrap(),
            disabled
        );
    }
    let turn = dispatch(
        &runtime,
        "turn/start",
        json!({"sessionId":second,"text":"verify disabled service"}),
    );
    let response = turn.response.unwrap();
    assert!(response["error"].is_null(), "{response}");
    tokio::time::timeout(Duration::from_secs(8), turn.pending.unwrap().run(notify))
        .await
        .unwrap();
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert_eq!(
        handshakes.load(Ordering::Relaxed),
        3 - usize::from(from_plugin)
    );
    stopped.store(true, Ordering::Relaxed);
    fixture.join().unwrap();
    model_fixture.join().unwrap();
}

fn legacy_plugin_db(root: &std::path::Path) -> std::path::PathBuf {
    let path = root.join("app.db");
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch(
        "CREATE TABLE plugins (
            id INTEGER PRIMARY KEY, uuid TEXT, plugin_id TEXT, source TEXT, name TEXT,
            description TEXT, version TEXT, install_dir TEXT, manifest TEXT, enabled NUMERIC,
            updated_at DATETIME
        );
        CREATE TABLE skills (
            id INTEGER PRIMARY KEY, name TEXT, plugin_uuid TEXT, install_dir TEXT,
            enabled NUMERIC, permissions TEXT, updated_at DATETIME
        );
        CREATE TABLE mcp_servers (
            id INTEGER PRIMARY KEY, uuid TEXT, plugin_uuid TEXT, name TEXT, transport TEXT,
            endpoint TEXT,args TEXT,env TEXT,headers TEXT,enabled NUMERIC,updated_at DATETIME
        );",
    )
    .unwrap();
    db.execute(
        "INSERT INTO plugins(uuid, source, name, install_dir, manifest, enabled)
         VALUES ('example','local','Fixture plugin',?1,'{}',1)",
        [root.to_str().unwrap()],
    )
    .unwrap();
    path
}

#[test]
fn desktop_installs_disabled_bundles_and_removes_only_managed_files() {
    let temp = tempfile::tempdir().unwrap();
    let app = temp.path().join("app");
    let db_path = app.join("aiclaw.db");
    let source = temp.path().join("Research kit");
    let skill = source.join("skills/report");
    let outside = temp.path().join("outside.txt");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::create_dir_all(source.join(".codex-plugin")).unwrap();
    std::fs::write(&outside, "Keep this file").unwrap();
    std::fs::write(
        skill.join("SKILL.md"),
        "---\nname: report\ndescription: Build a report\n---\nUse the report template.\n",
    )
    .unwrap();
    std::fs::write(skill.join("template.txt"), "Source template").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, skill.join("linked.txt")).unwrap();
    let manifest = source.join(".codex-plugin/plugin.json");
    std::fs::write(
        &manifest,
        r#"{"id":"test.report","name":"Research kit","schema_version":1,
            "permissions":["filesystem:read","network.access"]}"#,
    )
    .unwrap();
    let mcp = source.join(".mcp.json");
    std::fs::write(
        &mcp,
        r#"{"mcpServers":{"reports":{"url":"https://example.invalid/mcp",
            "headers":{"Authorization":"Bearer hidden-fixture"}}}}"#,
    )
    .unwrap();

    let runtime = Runtime::new(app.join("agent"), Some(db_path.clone()))
        .with_desktop_mail()
        .with_skills(temp.path().join("user"), app.clone())
        .with_mcp_config(app.join("mcp-servers.json"));
    let call = |method, input| dispatch(&runtime, method, input).response.unwrap();
    let rpc = |method, input| {
        let response = call(method, input);
        assert!(response["error"].is_null(), "{response}");
        response["result"].clone()
    };
    let valid_manifest = std::fs::read(&manifest).unwrap();
    std::fs::write(&manifest, r#"{"schema_version":1}"#).unwrap();
    let permissions = call("plugin/install", json!({"path":source}));
    assert!(
        permissions["error"]["message"]
            .as_str()
            .unwrap()
            .contains("network.access")
    );
    assert_eq!(std::fs::read_dir(app.join("plugins")).unwrap().count(), 0);
    std::fs::write(&manifest, valid_manifest).unwrap();
    let view = rpc("plugin/install", json!({"path":source}));
    let uuid = view["uuid"].as_str().unwrap();
    assert_eq!(view["skills"], 1);
    assert_eq!(view["mcp"], 1);
    assert_eq!(view["enabled"], false);
    assert_eq!(
        view["permissions"],
        json!(["filesystem.read", "network.access"])
    );
    assert!(!view.to_string().contains("hidden-fixture"));
    assert_eq!(rpc("skills/list", json!({})), json!([]));
    assert_eq!(
        rpc("plugin/contributions", json!({}))["mcpServers"],
        json!({})
    );

    let db = rusqlite::Connection::open(&db_path).unwrap();
    let saved: String = db
        .query_row(
            "SELECT install_dir FROM plugins WHERE uuid=?1",
            [uuid],
            |row| row.get(0),
        )
        .unwrap();
    let installed = std::path::Path::new(&saved);
    assert!(installed.starts_with(std::fs::canonicalize(&app).unwrap().join("plugins")));
    assert_eq!(
        std::fs::read_to_string(installed.join("skills/report/template.txt")).unwrap(),
        "Source template"
    );
    assert!(!installed.join("skills/report/linked.txt").exists());

    rpc("plugin/toggle", json!({"uuid":uuid,"enabled":true}));
    let skills = rpc("skills/list", json!({}));
    assert_eq!(skills[0]["name"], "report");
    let contributions = rpc("plugin/contributions", json!({}));
    assert_eq!(contributions["mcpServers"]["reports"], json!({}));
    assert!(!contributions.to_string().contains("hidden-fixture"));

    db.execute_batch(
        "CREATE TRIGGER fail_install BEFORE INSERT ON mcp_servers
         BEGIN SELECT RAISE(ABORT, 'fixture write failure'); END;
         CREATE TABLE plugin_configs (plugin_uuid TEXT, value TEXT);
         CREATE TABLE channel_bindings (plugin_uuid TEXT);
         CREATE TABLE channel_connections (plugin_uuid TEXT);",
    )
    .unwrap();
    let rejected = call("plugin/install", json!({"path":source}));
    assert!(rejected["error"].is_object());
    assert_eq!(std::fs::read_dir(app.join("plugins")).unwrap().count(), 1);
    assert_eq!(
        db.query_row("SELECT count(*) FROM plugins", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        1
    );
    db.execute_batch("DROP TRIGGER fail_install").unwrap();
    std::fs::write(
        &manifest,
        r#"{"contributes":{"skills":[{"dir":"../outside"}]}}"#,
    )
    .unwrap();
    let rejected = call("plugin/install", json!({"path":source}));
    assert!(
        rejected["error"]["message"]
            .as_str()
            .unwrap()
            .contains("插件目录内")
    );
    assert_eq!(std::fs::read_dir(app.join("plugins")).unwrap().count(), 1);

    db.execute(
        "INSERT INTO plugin_configs VALUES (?1, 'credential'), ('unrelated', 'keep')",
        [uuid],
    )
    .unwrap();
    db.execute(
        "INSERT INTO channel_bindings VALUES (?1), ('unrelated')",
        [uuid],
    )
    .unwrap();
    db.execute(
        "INSERT INTO channel_connections VALUES (?1), ('unrelated')",
        [uuid],
    )
    .unwrap();
    rpc("plugin/delete", json!({"uuid":uuid}));
    assert!(!installed.exists());
    assert!(source.is_dir());
    assert!(outside.is_file());
    assert_eq!(rpc("skills/list", json!({})), json!([]));
    assert_eq!(
        rpc("plugin/contributions", json!({}))["mcpServers"],
        json!({})
    );
    for table in [
        "plugins",
        "skills",
        "mcp_servers",
        "plugin_configs",
        "channel_bindings",
        "channel_connections",
    ] {
        let owner = if table == "plugins" {
            "uuid"
        } else {
            "plugin_uuid"
        };
        let count = db
            .query_row(
                &format!("SELECT count(*) FROM {table} WHERE {owner}=?1"),
                [uuid],
                |row| row.get::<_, i64>(0),
            )
            .unwrap();
        assert_eq!(count, 0, "{table}");
    }
    assert_eq!(
        db.query_row("SELECT value FROM plugin_configs", [], |row| row
            .get::<_, String>(0))
            .unwrap(),
        "keep"
    );
}

#[test]
fn desktop_plugin_settings_preserve_legacy_credentials_and_gate_mcp() {
    const LEGACY_CIPHERTEXT: &str =
        "enc:v1:l/pUnXZ61BNy/aULFowx7hlya3bq6ZtNQbPO1WBHFv0CXoUSHtWOQ6TGcZW5Cmo=";
    let temp = tempfile::tempdir().unwrap();
    let db_path = legacy_plugin_db(temp.path());
    let db = rusqlite::Connection::open(&db_path).unwrap();
    db.execute_batch(
        r#"CREATE TABLE plugin_configs (
            id INTEGER PRIMARY KEY, plugin_uuid TEXT NOT NULL, key TEXT NOT NULL,
            value TEXT, secret NUMERIC NOT NULL, updated_at DATETIME
         );
         CREATE UNIQUE INDEX idx_plugin_config_key ON plugin_configs(plugin_uuid,key);
         UPDATE plugins SET enabled=0, manifest='{
            "config":{"token":{"type":"string","secret":true,"required":true},
                       "region":{"type":"string","required":true},
                       "legacy":{"type":"string"}}
         }' WHERE uuid='example';
         INSERT INTO mcp_servers(uuid,plugin_uuid,name,transport,endpoint,enabled)
         VALUES ('config-server','example','reports','streamable_http','https://example.invalid/mcp',0);"#,
    ).unwrap();
    for (key, value, secret) in [
        ("token", LEGACY_CIPHERTEXT, true),
        ("legacy", "legacy-secret-from-older-manifest", true),
    ] {
        db.execute(
            "INSERT INTO plugin_configs(plugin_uuid,key,value,secret) VALUES('example',?1,?2,?3)",
            rusqlite::params![key, value, secret],
        )
        .unwrap();
    }
    let master_key = temp.path().join("secret.key");
    std::fs::write(&master_key, "00".repeat(32)).unwrap();

    let runtime = Runtime::new(temp.path().join("agent"), Some(db_path))
        .with_desktop_mail()
        .with_mcp_config(temp.path().join("mcp-servers.json"));
    let call = |method, input| dispatch(&runtime, method, input).response.unwrap();
    let rpc = |method, input| {
        let response = call(method, input);
        assert!(response["error"].is_null(), "{response}");
        response["result"].clone()
    };
    let fields = || rpc("plugin/config", json!({"uuid":"example"}))["fields"].clone();
    let set = |key: &str, value: &str| {
        call(
            "plugin/setConfig",
            json!({"uuid":"example","key":key,"value":value}),
        )
    };
    let toggle = |enabled| call("plugin/toggle", json!({"uuid":"example","enabled":enabled}));
    let list = || rpc("plugin/list", json!({}))["plugins"][1].clone();
    let contributions = || rpc("plugin/contributions", json!({}))["mcpServers"].clone();
    let first = fields();
    assert_eq!(first[2]["key"], "token");
    assert_eq!(first[2]["isSet"], true);
    assert!(first[2].get("value").is_none());
    assert_eq!(first[0]["key"], "legacy");
    assert_eq!(first[0]["secret"], true);
    assert!(first[0].get("value").is_none());
    assert!(!first.to_string().contains("desktop-fixture-key"));
    assert!(
        !first
            .to_string()
            .contains("legacy-secret-from-older-manifest")
    );
    assert_eq!(list()["missingConfig"], json!(["region"]));
    assert!(toggle(true)["error"].is_object());
    assert_eq!(contributions(), json!({}));
    assert!(set("undeclared", "not saved")["error"].is_object());
    assert!(
        call(
            "plugin/setConfig",
            json!({
                "uuid":"example","key":"region","value":"invalid","connectionId":"another"
            })
        )["error"]
            .is_object()
    );

    assert!(set("region", " cn-east ")["error"].is_null());
    assert_eq!(fields()[1]["value"], "cn-east");
    assert_eq!(list()["missingConfig"], json!([]));
    assert!(toggle(true)["error"].is_null());
    assert_eq!(contributions()["reports"], json!({}));
    assert!(set("token", "")["error"].is_object());
    assert!(set("token", "rotated-secret-fixture")["error"].is_null());
    let saved = db.query_row(
        "SELECT value, secret FROM plugin_configs WHERE plugin_uuid='example' AND connection_id='' AND key='token'",
        [], |row| Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?)),
    ).unwrap();
    assert!(saved.1 && saved.0.starts_with("enc:v1:") && saved.0 != LEGACY_CIPHERTEXT);
    assert!(!saved.0.contains("rotated-secret-fixture"));
    assert!(!fields().to_string().contains("rotated-secret-fixture"));
    assert!(
        db.execute(
            "INSERT INTO plugin_configs(plugin_uuid,connection_id,key,value,secret)
         VALUES('example','isolated','token','other-connection-secret',1)",
            [],
        )
        .is_ok()
    );

    std::fs::rename(&master_key, master_key.with_extension("backup")).unwrap();
    assert_eq!(list()["missingConfig"], json!(["token"]));
    assert_eq!(contributions(), json!({}));
    assert_eq!(fields()[2]["isSet"], false);
    std::fs::rename(master_key.with_extension("backup"), &master_key).unwrap();
    assert_eq!(contributions()["reports"], json!({}));
    assert!(toggle(false)["error"].is_null());
    assert!(set("token", "")["error"].is_null());
    assert_eq!(list()["missingConfig"], json!(["token"]));
    assert!(toggle(true)["error"].is_object());
}

#[tokio::test]
async fn executable_javascript_skill_runs_after_approval_and_stops() {
    check_executable_plugin_skill("node", "run.js", r#"
        const fs = require('node:fs');
        const input = JSON.parse(fs.readFileSync(0, 'utf8'));
        if (input.tool !== 'report') process.exit(2);
        fs.writeFileSync('started', 'yes');
        if (input.arguments.wait) {
          setTimeout(() => { fs.writeFileSync('late', 'bad'); }, 1500);
        } else {
          process.stdout.write(JSON.stringify({result:'report complete', token:input.config.token}));
        }
    "#).await;
}

#[tokio::test]
async fn executable_python_skill_runs_after_approval_and_stops() {
    check_executable_plugin_skill(
        "python3",
        "run.py",
        r#"
import json
import sys
import time
from pathlib import Path

payload = json.load(sys.stdin)
assert payload["tool"] == "report"
Path("started").write_text("yes")
if payload["arguments"]["wait"]:
    time.sleep(1.5)
    Path("late").write_text("bad")
else:
    print(json.dumps({"result":"report complete", "token":payload["config"]["token"]}))
"#,
    )
    .await;
}

async fn check_executable_plugin_skill(interpreter: &str, entry: &str, script: &str) {
    if std::process::Command::new(interpreter)
        .arg("--version")
        .output()
        .is_err()
    {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let app = temp.path().join("app");
    let db_path = app.join("aiclaw.db");
    let source = temp.path().join("report-plugin");
    let skill = source.join("skills/report");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(
        source.join("plugin.json"),
        r#"{
        "name":"Report bundle","schema_version":1,
        "permissions":["process.execute","secrets.read"],
        "contributes":{"skills":[{"dir":"skills/report"}]}
    }"#,
    )
    .unwrap();
    std::fs::write(
        skill.join("manifest.json"),
        json!({
            "name":"Report script","description":"Run a report",
            "main":entry,"permissions":["process.execute","secrets.read"],
            "config":{"token":{"type":"string","secret":true,"required":true}},
            "tools":[{"name":"report","description":"Create a local report",
                      "parameters":{"type":"object","properties":{"wait":{"type":"boolean"}}}}]
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(skill.join(entry), script).unwrap();
    let model_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}/v1", model_listener.local_addr().unwrap());
    let model = thread::spawn(move || {
        for index in 0..5 {
            let (mut stream, _) = model_listener.accept().unwrap();
            let body = request_body(&stream);
            let encoded = body.to_string();
            assert!(!encoded.contains("private-fixture-token"));
            start_sse(&mut stream);
            if index == 1 || index == 3 {
                let last = body["messages"].as_array().unwrap().last().unwrap()["content"]
                    .as_str()
                    .unwrap();
                if index == 1 {
                    assert!(last.contains("拒绝"), "{last}");
                } else {
                    assert!(last.contains("report complete"), "{last}");
                    assert!(last.contains("[REDACTED]"), "{last}");
                }
                send_answer(&mut stream, Protocol::Chat);
            } else {
                let tool = body["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find_map(|item| {
                        item["function"]["name"]
                            .as_str()
                            .filter(|name| name.starts_with("skill__report_"))
                    })
                    .expect("installed executable tool");
                let args = json!({"wait":index == 4}).to_string();
                send_event(
                    &mut stream,
                    json!({"choices":[{"finish_reason":"tool_calls","delta":{"tool_calls":[{
                        "index":0,"id":format!("report_{index}"),"type":"function","function":{"name":tool,"arguments":args}
                    }]}}]}),
                );
                write!(stream, "data: [DONE]\n\n").unwrap();
            }
        }
    });
    let runtime = Runtime::new(app.join("agent"), Some(db_path.clone()))
        .with_desktop_mail()
        .with_skills(temp.path().join("user"), app.clone());
    let rpc = |method, params| {
        let reply = dispatch(&runtime, method, params).response.unwrap();
        assert!(reply["error"].is_null(), "{reply}");
        reply["result"].clone()
    };
    let plugin = rpc("plugin/install", json!({"path":source}));
    let uuid = plugin["uuid"].as_str().unwrap();
    assert_eq!(plugin["missingConfig"], json!(["token"]));
    rpc(
        "plugin/setConfig",
        json!({"uuid":uuid,"key":"token","value":"private-fixture-token"}),
    );
    rpc("plugin/toggle", json!({"uuid":uuid,"enabled":true}));
    let installed: String = rusqlite::Connection::open(&db_path)
        .unwrap()
        .query_row(
            "SELECT install_dir FROM skills WHERE plugin_uuid=?1",
            [uuid],
            |row| row.get(0),
        )
        .unwrap();
    let started = std::path::Path::new(&installed).join("started");

    let (send, mut events) = tokio::sync::mpsc::unbounded_channel();
    let notify: Arc<dyn Fn(Value) + Send + Sync> = Arc::new(move |event| {
        let _ = send.send(event);
    });
    for attempt in 0..3 {
        let session = rpc(
            "session/start",
            json!({
                "model":{"model":"fixture","baseUrl":endpoint},"approvalPolicy":"always"
            }),
        );
        let session = session["sessionId"].as_str().unwrap();
        let turn = dispatch(
            &runtime,
            "turn/start",
            json!({"sessionId":session,"text":"run the report"}),
        );
        assert!(turn.response.unwrap()["error"].is_null());
        let job = tokio::spawn(turn.pending.unwrap().run(notify.clone()));
        let approval = wait_event(&mut events, "approval/request").await;
        assert_eq!(approval["params"]["kind"], "tool");
        assert!(approval.to_string().contains("Report script"));
        assert!(!started.exists());
        rpc(
            "approval/respond",
            json!({"id":approval["id"],"approved":attempt > 0}),
        );
        if attempt == 2 {
            tokio::time::timeout(Duration::from_secs(5), async {
                while !started.exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            assert_eq!(
                rpc("turn/interrupt", json!({"sessionId":session}))["interrupted"],
                true
            );
        }
        tokio::time::timeout(Duration::from_secs(8), job)
            .await
            .unwrap()
            .unwrap();
        if attempt == 0 {
            assert!(!started.exists());
        } else {
            std::fs::remove_file(&started).unwrap();
        }
    }
    tokio::time::sleep(Duration::from_millis(1600)).await;
    assert!(!std::path::Path::new(&installed).join("late").exists());
    model.join().unwrap();
}

#[test]
fn desktop_channels_migrate_legacy_bindings_and_keep_account_settings_isolated() {
    const TELEGRAM: &str = "fa92674e-9103-55f4-892b-08e590d18975";
    const LEGACY_CIPHERTEXT: &str =
        "enc:v1:l/pUnXZ61BNy/aULFowx7hlya3bq6ZtNQbPO1WBHFv0CXoUSHtWOQ6TGcZW5Cmo=";
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("aiclaw.db");
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch(
        "CREATE TABLE plugins (
             id INTEGER PRIMARY KEY, uuid TEXT NOT NULL UNIQUE, plugin_id TEXT, source TEXT NOT NULL,
             name TEXT NOT NULL, description TEXT, version TEXT, install_dir TEXT NOT NULL,
             manifest TEXT, enabled NUMERIC NOT NULL, created_at DATETIME, updated_at DATETIME
         );
         CREATE TABLE plugin_configs (
             id INTEGER PRIMARY KEY, plugin_uuid TEXT NOT NULL, key TEXT NOT NULL,
             value TEXT, secret NUMERIC NOT NULL, updated_at DATETIME
         );
         CREATE UNIQUE INDEX idx_plugin_config_key ON plugin_configs(plugin_uuid,key);
         CREATE TABLE channel_bindings (
             id INTEGER PRIMARY KEY, plugin_uuid TEXT NOT NULL, channel_id TEXT NOT NULL,
             external_key TEXT NOT NULL, display_name TEXT, thread_uuid TEXT, provider_id INTEGER,
             model_name TEXT, allowed NUMERIC NOT NULL, last_message DATETIME,
             created_at DATETIME, updated_at DATETIME
         );
         CREATE UNIQUE INDEX idx_channel_binding_key ON channel_bindings(plugin_uuid,channel_id,external_key);",
    ).unwrap();
    db.execute(
        "INSERT INTO plugins(uuid,plugin_id,source,name,install_dir,manifest,enabled)
         VALUES (?1,'aiclaw.telegram','builtin','Telegram','legacy-directory','{}',1)",
        [TELEGRAM],
    )
    .unwrap();
    db.execute(
        "INSERT INTO plugin_configs(plugin_uuid,key,value,secret)
         VALUES (?1,'bot_token',?2,1),('retained-local-plugin','token','retained',0)",
        rusqlite::params![TELEGRAM, LEGACY_CIPHERTEXT],
    )
    .unwrap();
    db.execute(
        "INSERT INTO channel_bindings(plugin_uuid,channel_id,external_key,display_name,thread_uuid,allowed)
         VALUES (?1,'telegram','123/9','Fixture topic','c_old',0)",
        [TELEGRAM],
    ).unwrap();
    std::fs::write(temp.path().join("secret.key"), "00".repeat(32)).unwrap();

    let host = || {
        Runtime::new(temp.path().join("agent"), Some(path.clone()))
            .with_desktop_mail()
            .with_desktop_channels()
            .unwrap()
    };
    let _migration = host();
    let runtime = host();
    let dispatch = |method, params| dispatch(&runtime, method, params).response.unwrap();
    let rpc = |method, params| {
        let response = dispatch(method, params);
        assert!(response["error"].is_null(), "{response}");
        response["result"].clone()
    };
    let plugins = rpc("plugin/list", json!({}));
    let telegram = plugins["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|plugin| plugin["uuid"] == TELEGRAM)
        .unwrap();
    assert_eq!(telegram["enabled"], true);
    assert_eq!(telegram["transportAvailable"], true);
    let migrated = telegram["connections"].as_array().unwrap();
    assert_eq!(migrated.len(), 1);
    assert_eq!(migrated[0]["missingConfig"], json!([]));
    let first = migrated[0]["uuid"].as_str().unwrap();
    let config = rpc(
        "plugin/config",
        json!({"uuid":TELEGRAM,"connectionId":first}),
    );
    assert_eq!(config["fields"][0]["isSet"], true);
    assert!(config["fields"][0].get("value").is_none());
    assert!(!config.to_string().contains(LEGACY_CIPHERTEXT));
    let received = rpc("channel/bindings", json!({}));
    assert_eq!(received["bindings"][0]["connectionId"], first);
    assert_eq!(received["bindings"][0]["sessionId"], "c_old");
    assert_eq!(received["bindings"][0]["approvalPolicy"], "never");

    let newer = rpc(
        "channel/connectionCreate",
        json!({"pluginUuid":TELEGRAM,"name":"Second bot"}),
    );
    let second = newer["uuid"].as_str().unwrap();
    assert_eq!(newer["missingConfig"], json!(["bot_token"]));
    rpc(
        "plugin/setConfig",
        json!({"uuid":TELEGRAM,"connectionId":second,"key":"bot_token","value":"123:fixture-updated"}),
    );
    let saved: String = db.query_row(
        "SELECT value FROM plugin_configs WHERE plugin_uuid=?1 AND connection_id=?2 AND key='bot_token'",
        rusqlite::params![TELEGRAM,second], |row|row.get(0),
    ).unwrap();
    assert!(saved.starts_with("enc:v1:") && !saved.contains("fixture-updated"));
    rpc(
        "channel/connectionRename",
        json!({"uuid":second,"name":"  Renamed  "}),
    );
    let second_ready = rpc("plugin/list", json!({}))["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|plugin| {
            plugin["connections"]
                .as_array()?
                .iter()
                .find(|row| row["uuid"] == second)
                .cloned()
        })
        .unwrap();
    assert_eq!(second_ready["name"], "Renamed");
    assert_eq!(second_ready["missingConfig"], json!([]));

    db.execute(
        "INSERT INTO channel_bindings (plugin_uuid,channel_id,connection_id,external_key,thread_uuid,allowed)
         VALUES (?1,'telegram',?2,'123/9','c_second',0)",
        rusqlite::params![TELEGRAM,second],
    ).unwrap();
    let other = rpc(
        "channel/connectionCreate",
        json!({
            "pluginUuid":"d1862d79-492c-515a-83e9-234cc83ee71a","name":"Feishu bot"
        }),
    );
    let other_id = other["uuid"].as_str().unwrap();
    let crossing = dispatch(
        "plugin/setConfig",
        json!({
            "uuid":TELEGRAM,"connectionId":other_id,"key":"bot_token","value":"must not be stored"
        }),
    );
    assert!(crossing["error"].is_object());
    let mut key = json!({"pluginUuid":TELEGRAM,"channelId":"telegram","connectionId":first,
        "externalKey":"123/9","providerId":2,"model":"fixture","approvalPolicy":"always"});
    assert!(dispatch("channel/authorize", key.clone())["error"].is_object());
    key["approvalPolicy"] = json!("bypass");
    rpc("channel/authorize", key.clone());
    let snapshot = rpc("channel/bindings", json!({}));
    let binding = |id: &str| {
        snapshot["bindings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["connectionId"] == id)
            .unwrap()
    };
    assert_eq!(binding(first)["allowed"], true);
    assert_eq!(binding(first)["approvalPolicy"], "bypass");
    assert_eq!(binding(first)["providerId"], 2);
    assert_eq!(binding(second)["allowed"], false);
    assert_eq!(binding(second)["sessionId"], "c_second");
    rpc("channel/revoke", key);
    rpc("channel/connectionDelete", json!({"uuid":second}));
    let survivors = rpc("channel/bindings", json!({}));
    assert_eq!(survivors["bindings"].as_array().unwrap().len(), 1);
    assert_eq!(survivors["bindings"][0]["connectionId"], first);
    assert_eq!(survivors["bindings"][0]["sessionId"], "c_old");
    assert_eq!(survivors["bindings"][0]["allowed"], false);
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM plugin_configs WHERE connection_id=?1",
            [second],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
    assert_eq!(
        db.query_row(
            "SELECT value FROM plugin_configs WHERE plugin_uuid='retained-local-plugin'",
            [],
            |row| row.get::<_, String>(0)
        )
        .unwrap(),
        "retained"
    );
    assert_eq!(rpc("channel/status", json!({}))["channels"], json!([]));
}

async fn wait_for_mcp_delete(closed: &Mutex<Vec<String>>, expected: &str) {
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            if closed
                .lock()
                .unwrap()
                .iter()
                .any(|session| session == expected)
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

fn http_fixture_request(stream: &TcpStream) -> Option<(String, Value)> {
    let (head, bytes) = http_fixture_raw_request(stream)?;
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    };
    Some((head, body))
}

fn http_fixture_raw_request(stream: &TcpStream) -> Option<(String, Vec<u8>)> {
    let mut input = BufReader::new(stream);
    let mut head = String::new();
    while !head.ends_with("\r\n\r\n") {
        match input.read_line(&mut head) {
            Ok(0) => return None,
            Ok(_) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::ConnectionReset
                ) =>
            {
                return None;
            }
            Err(error) => panic!("{error}"),
        }
    }
    let length = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().unwrap())
        })
        .unwrap_or_default();
    let mut bytes = vec![0; length];
    input.read_exact(&mut bytes).unwrap();
    Some((head, bytes))
}

fn return_http(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    headers: &[(&str, &str)],
    body: &str,
) {
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    )
    .unwrap();
    if !content_type.is_empty() {
        write!(stream, "Content-Type: {content_type}\r\n").unwrap();
    }
    for (name, value) in headers {
        write!(stream, "{name}: {value}\r\n").unwrap();
    }
    write!(stream, "\r\n{body}").unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn desktop_mcp_probes_a_saved_stdio_server_even_when_disabled() {
    let temp = tempfile::tempdir().unwrap();
    let settings = temp.path().join("mcp-servers.json");
    let script = r#"
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-11-25","capabilities":{"tools":{}},"serverInfo":{"name":"fixture","version":"1"}}}\n' "$id" ;;
    *'"method":"tools/list"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"read","inputSchema":{"type":"object"},"annotations":{"readOnlyHint":true}}]}}\n' "$id" ;;
  esac
done
"#;
    let runtime = Runtime::new(temp.path().join("home"), None).with_mcp_config(settings);
    let reply = dispatch(&runtime,"mcp/write",json!({"servers":[{"id":"local","label":"fixture","enabled":false,"transport":"stdio","command":"/bin/sh","args":["-c",script]}]})).response.unwrap();
    assert!(reply["error"].is_null(), "{reply}");
    let result = runtime
        .mcp_probe_request(
            br#"{"jsonrpc":"2.0","method":"mcp/probe","id":3,"params":{"id":"local"}}"#,
        )
        .unwrap()
        .await;
    assert_eq!(result["result"]["ok"], true, "{result}");
    assert_eq!(result["result"]["tools"][0]["name"], "read");
}

#[cfg(unix)]
#[tokio::test]
async fn mcp_tool_change_replaces_catalog_between_model_samples() {
    let temp = tempfile::tempdir().unwrap();
    let settings = temp.path().join("mcp-servers.json");
    let script = r#"
tool=read_before
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-11-25","capabilities":{"tools":{"listChanged":true}},"serverInfo":{"name":"fixture","version":"1"}}}\n' "$id"
      ;;
    *'"method":"tools/list"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"%s","inputSchema":{"type":"object"},"annotations":{"readOnlyHint":true}}]}}\n' "$id" "$tool"
      ;;
    *'"method":"tools/call"'*)
      case "$line" in
        *"\"name\":\"$tool\""*) ;;
        *) exit 1 ;;
      esac
      if [ "$tool" = read_before ]; then
        tool=read_after
        printf '{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}\n'
        # Give the peer's notification handler a chance to run before sending the result.
        sleep 0.1
      fi
      printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"%s"}]}}\n' "$id" "$tool"
      ;;
  esac
done
"#;
    std::fs::write(&settings, json!([{
        "id":"local","label":"fixture","enabled":true,"transport":"stdio","command":"/bin/sh","args":["-c",script]
    }]).to_string()).unwrap();

    let provider = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}/v1", provider.local_addr().unwrap());
    let fixture = thread::spawn(move || {
        for (index, expected) in ["read_before", "read_after", "read_after"]
            .into_iter()
            .enumerate()
        {
            let (mut stream, _) = provider.accept().unwrap();
            let request = request_body(&stream);
            let names = request["tools"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|tool| tool["function"]["name"].as_str())
                .filter(|name| name.starts_with("mcp__"))
                .collect::<Vec<_>>();
            assert_eq!(names.len(), 1, "{names:?}");
            assert!(names[0].contains(expected), "{names:?}");
            if index > 0 {
                assert_eq!(
                    request["messages"].as_array().unwrap().last().unwrap()["content"],
                    "read_after"
                );
            }
            start_sse(&mut stream);
            if index < 2 {
                send_event(
                    &mut stream,
                    json!({"choices":[{"delta":{"tool_calls":[
                    {"index":0,"type":"function","id":format!("catalog-{index}"),"function":{"name":names[0],"arguments":"{}"}}
                ]},"finish_reason":"tool_calls"}]}),
                );
                write!(stream, "data: [DONE]\n\n").unwrap();
            } else {
                send_answer(&mut stream, Protocol::Chat);
            }
        }
    });

    let runtime = Runtime::new(temp.path().join("agent-home"), None).with_mcp_config(settings);
    let session = dispatch(
        &runtime,
        "session/start",
        json!({
            "model":{"model":"fixture","baseUrl":base_url},"approvalPolicy":"always"
        }),
    )
    .response
    .unwrap()["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    let turn = dispatch(
        &runtime,
        "turn/start",
        json!({"sessionId":session,"text":"Observe the fixture tools"}),
    );
    let events = Arc::new(Mutex::new(Vec::new()));
    let recorder = events.clone();
    tokio::time::timeout(
        Duration::from_secs(8),
        turn.pending.unwrap().run(Arc::new(move |event| {
            recorder.lock().unwrap().push(event);
        })),
    )
    .await
    .unwrap();
    fixture.join().unwrap();
    let events = events.lock().unwrap();
    assert!(events.last().unwrap()["params"]["error"].is_null());
    let updates = events
        .iter()
        .filter(|event| event["method"] == "session/toolsUpdated")
        .collect::<Vec<_>>();
    assert_eq!(updates.len(), 2);
    assert!(
        updates[0]["params"]["tools"]
            .to_string()
            .contains("read_before")
    );
    assert!(
        updates[1]["params"]["tools"]
            .to_string()
            .contains("read_after")
    );
    assert!(
        !updates[1]["params"]["tools"]
            .to_string()
            .contains("read_before")
    );
    assert!(
        !events
            .iter()
            .any(|event| event["method"] == "approval/request")
    );
    runtime.interrupt_all();
}

#[cfg(unix)]
#[tokio::test]
async fn stopping_an_inflight_mcp_call_reconnects_without_replay() {
    check_inflight_mcp("sync").await;
}

#[cfg(unix)]
#[tokio::test]
async fn async_mcp_progress_completes_or_cancels_without_replay() {
    check_inflight_mcp("complete").await;
    check_inflight_mcp("cancel").await;
}

#[cfg(unix)]
async fn check_inflight_mcp(mode: &'static str) {
    let temp = tempfile::tempdir().unwrap();
    let settings = temp.path().join("mcp-servers.json");
    let trace = temp.path().join("trace.log");
    let script = r#"
printf 'start\n' >> "$TRACE_FILE"
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-11-25","capabilities":{"tools":{},"extensions":{"io.modelcontextprotocol/tasks":{}}},"serverInfo":{"name":"fixture","version":"1"}}}\n' "$id"
      ;;
    *'"method":"tools/list"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"hold","inputSchema":{"type":"object"},"annotations":{"readOnlyHint":true}}]}}\n' "$id"
      ;;
    *'"method":"tools/call"'*)
      printf 'call\n' >> "$TRACE_FILE"
      if [ "$MODE" = sync ]; then sleep 30; else
        printf '{"jsonrpc":"2.0","id":%s,"result":{"resultType":"task","taskId":"job","status":"working","statusMessage":"stage-one","createdAt":"now","lastUpdatedAt":"now","ttlMs":null,"pollIntervalMs":250}}\n' "$id"
      fi
      ;;
    *'"method":"tasks/get"'*)
      printf 'poll\n' >> "$TRACE_FILE"
      if [ -z "$polled" ]; then
        polled=1
        printf '{"jsonrpc":"2.0","id":%s,"result":{"resultType":"complete","taskId":"job","status":"working","statusMessage":"stage-two","createdAt":"now","lastUpdatedAt":"now","ttlMs":null,"pollIntervalMs":250}}\n' "$id"
        continue
      fi
      printf '{"jsonrpc":"2.0","id":%s,"result":{"resultType":"complete","taskId":"job","status":"completed","createdAt":"now","lastUpdatedAt":"now","ttlMs":null,"result":{"content":[{"type":"text","text":"remote-done"}]}}}\n' "$id"
      ;;
    *'"method":"tasks/cancel"'*)
      printf 'cancel\n' >> "$TRACE_FILE"
      printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id"
      ;;
  esac
done
"#;
    std::fs::write(
        &settings,
        json!([{"id":"local","label":"fixture","enabled":true,"transport":"stdio","command":"/bin/sh",
            "args":["-c",script],"env":{"TRACE_FILE":trace,"MODE":mode}}]).to_string(),
    ).unwrap();

    let provider = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}/v1", provider.local_addr().unwrap());
    let model = thread::spawn(move || {
        for index in 0..2 {
            let (mut stream, _) = provider.accept().unwrap();
            let request = request_body(&stream);
            let name = request["tools"]
                .as_array()
                .unwrap()
                .iter()
                .find_map(|tool| {
                    tool["function"]["name"]
                        .as_str()
                        .filter(|name| name.contains("__hold_"))
                })
                .unwrap();
            start_sse(&mut stream);
            if index == 0 {
                send_event(
                    &mut stream,
                    json!({"choices":[{"delta":{"tool_calls":[
                    {"index":0,"type":"function","id":"pending-remote","function":{"name":name,"arguments":"{}"}}
                ]},"finish_reason":"tool_calls"}]}),
                );
                write!(stream, "data: [DONE]\n\n").unwrap();
            } else {
                assert!(
                    request["messages"]
                        .to_string()
                        .contains(if mode == "complete" {
                            "remote-done"
                        } else {
                            "结果待核对"
                        })
                );
                send_answer(&mut stream, Protocol::Chat);
            }
        }
    });

    let runtime = Runtime::new(temp.path().join("agent-home"), None)
        .with_mcp_config(settings)
        .with_live_timeline();
    let opened = dispatch(
        &runtime,
        "session/start",
        json!({"model":{"model":"fixture","baseUrl":base_url}}),
    )
    .response
    .unwrap();
    let session = opened["result"]["sessionId"].as_str().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let notify: Arc<dyn Fn(Value) + Send + Sync> = Arc::new(move |event| {
        if event["method"] == "item/progress" {
            tx.send(event).unwrap();
        }
    });
    let turn = dispatch(
        &runtime,
        "turn/start",
        json!({"sessionId":session,"text":"Start a slow fixture operation","requestId":"lost-ack"}),
    );
    let running = tokio::spawn(turn.pending.unwrap().run(notify.clone()));
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if std::fs::read_to_string(&trace)
                .is_ok_and(|text| text.lines().any(|line| line == "call"))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let retry = dispatch(
        &runtime,
        "turn/start",
        json!({"sessionId":session,"text":"Start a slow fixture operation","requestId":"lost-ack"}),
    );
    assert!(retry.pending.is_none());
    assert_eq!(
        retry.response.unwrap()["result"]["turnId"],
        turn.response.unwrap()["result"]["turnId"]
    );
    if mode == "sync" {
        // Copy the database while the remote side effect is outstanding, before
        // dropping the worker can clean up. Reopening must never run it again.
        let recovered = tempfile::tempdir().unwrap();
        rusqlite::Connection::open(temp.path().join("agent-home/sessions.db"))
            .unwrap()
            .execute(
                "VACUUM INTO ?1",
                [recovered.path().join("sessions.db").to_str().unwrap()],
            )
            .unwrap();
        let restarted = Runtime::new(recovered.path().to_owned(), None);
        let work = dispatch(&restarted, "session/work", json!({"sessionId":session}))
            .response
            .unwrap();
        assert_eq!(work["result"]["pending"][0]["state"], "uncertain");
        let replay = dispatch(
            &restarted,
            "turn/start",
            json!({
                "sessionId":session,"text":"Start a slow fixture operation","requestId":"lost-ack"
            }),
        );
        assert!(replay.pending.is_none());
        assert!(replay.response.unwrap()["result"]["turnId"].is_string());
        let conflict = dispatch(
            &restarted,
            "turn/start",
            json!({
                "sessionId":session,"text":"different","requestId":"lost-ack"
            }),
        );
        assert!(conflict.response.unwrap()["error"].is_object());
    }
    if mode != "sync" {
        let progress = tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(progress["params"]["message"], "stage-one");
        let next = tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(next["params"]["message"], "stage-two");
        assert_eq!(progress["params"]["itemId"], next["params"]["itemId"]);
        assert!(
            runtime.write_timeline_snapshot(
                json!({"id":10,"method":"session/snapshot","params":{"sessionId":session}})
                    .to_string()
                    .as_bytes(),
                &|snapshot| assert!(
                    snapshot["result"]["liveItems"]
                        .to_string()
                        .contains("stage-two"),
                    "{snapshot}"
                ),
            )
        );
    }
    if mode == "complete" {
        tokio::time::timeout(Duration::from_secs(5), running)
            .await
            .unwrap()
            .unwrap();
        model.join().unwrap();
        assert_eq!(
            std::fs::read_to_string(trace).unwrap(),
            "start\ncall\npoll\npoll\n"
        );
        runtime.interrupt_all();
        return;
    }
    let response = dispatch(&runtime, "turn/interrupt", json!({"sessionId":session}))
        .response
        .unwrap();
    assert_eq!(response["result"]["interrupted"], true);
    tokio::time::timeout(Duration::from_secs(3), running)
        .await
        .unwrap()
        .unwrap();

    let follow = dispatch(
        &runtime,
        "turn/start",
        json!({"sessionId":session,"text":"Continue without repeating the fixture call"}),
    );
    tokio::time::timeout(Duration::from_secs(5), follow.pending.unwrap().run(notify))
        .await
        .unwrap();
    model.join().unwrap();
    assert_eq!(
        std::fs::read_to_string(trace).unwrap(),
        if mode == "sync" {
            "start\ncall\nstart\n"
        } else {
            "start\ncall\npoll\ncancel\n"
        }
    );
    runtime.interrupt_all();
}

#[tokio::test]
async fn desktop_mcp_oauth_validates_callback_refreshes_and_preserves_saved_credentials() {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use sha2::{Digest, Sha256};
    use std::collections::HashMap;
    use url::Url;

    let temp = tempfile::tempdir().unwrap();
    let settings = temp.path().join("mcp-servers.json");
    let data_home = temp.path().join("agent-home");
    let database = temp.path().join("shared").join("aiclaw.db");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let resource = format!("{origin}/mcp");
    let server_origin = origin.clone();
    let server_resource = resource.clone();
    let challenge = Arc::new(Mutex::new(String::new()));
    let expected_challenge = challenge.clone();
    let (token_count, server_count) = mpsc::channel();
    let server = thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let Some((head, bytes)) = http_fixture_raw_request(&stream) else {
                continue;
            };
            let line = head.lines().next().unwrap();
            let request_target = line.split_ascii_whitespace().nth(1).unwrap();
            let reply = match request_target {
                "/mcp" if line.starts_with("GET") => {
                    let challenge = format!(
                        "Bearer resource_metadata=\"{server_origin}/metadata\", scope=\"docs:read\""
                    );
                    return_http(
                        &mut stream,
                        "401 Unauthorized",
                        "",
                        &[("WWW-Authenticate", &challenge)],
                        "",
                    );
                    continue;
                }
                "/metadata" => {
                    json!({"resource":server_resource,"authorization_servers":[server_origin]})
                }
                "/.well-known/oauth-authorization-server" => json!({
                    "issuer":server_origin,
                    "authorization_endpoint":format!("{server_origin}/authorize"),
                    "token_endpoint":format!("{server_origin}/token"),
                    "registration_endpoint":format!("{server_origin}/register"),
                    "code_challenge_methods_supported":["S256"],
                    "authorization_response_iss_parameter_supported":true,
                }),
                "/register" => {
                    let body: Value = serde_json::from_slice(&bytes).unwrap();
                    let redirect = Url::parse(body["redirect_uris"][0].as_str().unwrap()).unwrap();
                    assert_eq!(redirect.host_str(), Some("127.0.0.1"));
                    assert_eq!(redirect.path(), "/oauth/callback");
                    json!({"client_id":"fixture-app","token_endpoint_auth_method":"none"})
                }
                "/token" => {
                    let form = url::form_urlencoded::parse(&bytes)
                        .into_owned()
                        .collect::<HashMap<_, _>>();
                    assert_eq!(form["client_id"], "fixture-app");
                    assert_eq!(form["resource"], server_resource);
                    token_count.send(form["grant_type"].clone()).unwrap();
                    match form["grant_type"].as_str() {
                        "authorization_code" => {
                            assert_eq!(form["code"], "fixture-code");
                            let hash = URL_SAFE_NO_PAD
                                .encode(Sha256::digest(form["code_verifier"].as_bytes()));
                            assert_eq!(hash, *expected_challenge.lock().unwrap());
                            json!({"access_token":"fixture-access-first","refresh_token":"fixture-refresh","token_type":"Bearer"})
                        }
                        "refresh_token" => {
                            assert_eq!(form["refresh_token"], "fixture-refresh");
                            json!({"access_token":"fixture-access-second","refresh_token":"fixture-rotated","token_type":"Bearer","expires_in":3600})
                        }
                        _ => panic!("unexpected grant"),
                    }
                }
                "/mcp" if line.starts_with("POST") => {
                    if !head.lines().any(|line| {
                        line.eq_ignore_ascii_case("authorization: Bearer fixture-access-second")
                    }) {
                        return_http(
                            &mut stream,
                            "401 Unauthorized",
                            "",
                            &[("WWW-Authenticate", "Bearer error=\"invalid_token\"")],
                            "",
                        );
                        continue;
                    }
                    let request: Value = serde_json::from_slice(&bytes).unwrap();
                    let result = match request["method"].as_str() {
                        Some("initialize") => json!({
                            "protocolVersion":"2025-11-25","capabilities":{"tools":{}},
                            "serverInfo":{"name":"fixture","version":"1"}
                        }),
                        Some("tools/list") => json!({"tools":[{
                            "name":"lookup", "description":"returned fixture-access-second",
                            "inputSchema":{"type":"object","properties":{}}
                        }]}),
                        Some("notifications/initialized") => {
                            return_http(&mut stream, "202 Accepted", "", &[], "");
                            continue;
                        }
                        _ => panic!("unexpected RPC"),
                    };
                    json!({"jsonrpc":"2.0","id":request["id"],"result":result})
                }
                "/done" => break,
                _ => panic!("unexpected OAuth fixture path: {line}"),
            };
            return_http(
                &mut stream,
                "200 OK",
                "application/json",
                &[],
                &reply.to_string(),
            );
        }
    });

    let runtime =
        Runtime::new(data_home.clone(), Some(database.clone())).with_mcp_config(settings.clone());
    let written = dispatch(&runtime, "mcp/write", json!({"servers":[{
        "id":"oauth","label":"OAuth fixture","transport":"http","enabled":true,"oauth":true,"url":resource,
    }]})).response.unwrap();
    assert!(written.get("error").is_none(), "{written}");
    let request = |runtime: &Runtime, method: &str| {
        runtime
            .mcp_oauth_request(
                json!({"jsonrpc":"2.0","id":1,"method":method,"params":{"url":resource}})
                    .to_string()
                    .as_bytes(),
            )
            .unwrap()
    };
    let probe = |runtime: &Runtime| {
        runtime
            .mcp_probe_request(
                br#"{"jsonrpc":"2.0","id":1,"method":"mcp/probe","params":{"id":"oauth"}}"#,
            )
            .unwrap()
    };
    assert_eq!(probe(&runtime).await["result"]["ok"], false);
    let login = request(&runtime, "mcp/oauth/login").await;
    assert_eq!(login["result"]["state"], "authorizing", "{login}");
    let authorize = Url::parse(login["result"]["authorizationUrl"].as_str().unwrap()).unwrap();
    let params = authorize
        .query_pairs()
        .into_owned()
        .collect::<HashMap<_, _>>();
    *challenge.lock().unwrap() = params["code_challenge"].clone();
    assert_eq!(params["code_challenge_method"], "S256");
    assert_eq!(params["scope"], "docs:read");
    assert_eq!(params["resource"], resource);
    let browser = reqwest::Client::builder().no_proxy().build().unwrap();
    let callback = |state: &str, issuer: &str| {
        let mut url = Url::parse(&params["redirect_uri"]).unwrap();
        url.query_pairs_mut()
            .append_pair("state", state)
            .append_pair("iss", issuer)
            .append_pair("code", "fixture-code");
        url
    };
    for address in [
        callback("bad-state", &origin),
        callback(&params["state"], &format!("{origin}/wrong")),
    ] {
        assert_eq!(browser.get(address).send().await.unwrap().status(), 400);
    }
    assert!(server_count.try_recv().is_err());
    let pending = request(&runtime, "mcp/oauth/status").await;
    assert_eq!(pending["result"]["state"], "authorizing");
    assert!(pending["result"].get("authorizationUrl").is_none());
    assert_eq!(
        browser
            .get(callback(&params["state"], &origin))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        server_count.recv_timeout(Duration::from_secs(1)).unwrap(),
        "authorization_code"
    );
    let connected = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let status = request(&runtime, "mcp/oauth/status").await;
            if status["result"]["state"] != "authorizing" {
                break status;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(connected["result"]["state"], "connected", "{connected}");
    let result = probe(&runtime).await;
    assert_eq!(result["result"]["ok"], true, "{result}");
    assert_eq!(result["result"]["tools"][0]["name"], "lookup");
    assert!(!result.to_string().contains("fixture-access-second"));
    assert_eq!(
        server_count.recv_timeout(Duration::from_secs(1)).unwrap(),
        "refresh_token"
    );
    let encoded = std::fs::read_to_string(database.with_file_name("mcp-oauth.enc")).unwrap();
    assert!(encoded.starts_with("enc:v1:"));
    assert!(!encoded.contains("fixture-rotated"));
    let restarted = Runtime::new(data_home, Some(database)).with_mcp_config(settings);
    assert_eq!(
        request(&restarted, "mcp/oauth/status").await["result"]["state"],
        "connected"
    );
    assert_eq!(probe(&restarted).await["result"]["ok"], true);
    assert!(server_count.try_recv().is_err());
    assert_eq!(
        request(&restarted, "mcp/oauth/logout").await["result"]["disconnected"],
        true
    );
    assert_eq!(probe(&restarted).await["result"]["ok"], false);
    assert_eq!(
        request(&restarted, "mcp/oauth/status").await["result"]["state"],
        "needs_login"
    );
    let _ = browser.get(format!("{origin}/done")).send().await;
    server.join().unwrap();
}

#[tokio::test]
async fn desktop_search_uses_saved_engines_and_live_sources() {
    let temp = tempfile::tempdir().unwrap();
    let database = temp.path().join("app").join("aiclaw.db");
    let home = temp.path().join("agent-home");
    let search = TcpListener::bind("127.0.0.1:0").unwrap();
    let model = TcpListener::bind("127.0.0.1:0").unwrap();
    let search_url = format!("http://{}", search.local_addr().unwrap());
    let model_url = format!("http://{}/v1", model.local_addr().unwrap());
    let key = "fixture-search-secret";
    let link = "https://example.com/article";
    let search_fixture = thread::spawn(move || {
        for kind in ["serpapi", "aliyun-iqs", "tavily", "tavily"] {
            let (mut stream, _) = search.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let (head, bytes) = http_fixture_raw_request(&stream).unwrap();
            let line = head.lines().next().unwrap();
            let content = match kind {
                "serpapi" => {
                    assert!(line.starts_with("GET /proxy/search.json?"));
                    let target = line.split_ascii_whitespace().nth(1).unwrap();
                    let pairs = url::Url::parse(&format!("http://fixture{target}"))
                        .unwrap()
                        .query_pairs()
                        .into_owned()
                        .collect::<std::collections::HashMap<_, _>>();
                    assert_eq!(pairs["engine"], "bing");
                    assert_eq!(pairs["api_key"], key);
                    assert_eq!(pairs["num"], "3");
                    assert_eq!(pairs["q"], "probe");
                    json!({"organic_results":[{"title":"Lookup","link":link,"snippet":"Summary"}]})
                }
                "aliyun-iqs" => {
                    assert!(line.starts_with("POST /search/unified HTTP"));
                    assert!(
                        head.lines()
                            .any(|line| line == format!("authorization: Bearer {key}"))
                    );
                    let body: Value = serde_json::from_slice(&bytes).unwrap();
                    assert_eq!(body["advancedParams"]["numResults"], 3);
                    assert_eq!(body["engineType"], "LiteAdvanced");
                    json!({"pageItems":[{"title":"Lookup","link":link,"mainText":"Summary"}]})
                }
                _ => {
                    assert!(line.starts_with("POST /search HTTP"));
                    let body: Value = serde_json::from_slice(&bytes).unwrap();
                    assert_eq!(body["max_results"], 2);
                    assert_eq!(body["api_key"], key);
                    assert_eq!(body["query"], "working search");
                    json!({"results":[{"title":"Lookup","url":format!("{link}#details"),"content":format!("Summary and {key}")}]})
                }
            };
            return_http(
                &mut stream,
                "200 OK",
                "application/json",
                &[],
                &content.to_string(),
            );
        }
    });
    let model_fixture = thread::spawn(move || {
        for index in 0..5 {
            let (mut stream, _) = model.accept().unwrap();
            let body = request_body(&stream);
            let declares = body["tools"]
                .as_array()
                .unwrap_or(&Vec::new())
                .iter()
                .any(|tool| tool["function"]["name"] == "web_search");
            assert_eq!(declares, index < 2);
            assert!(!body.to_string().contains(key));
            start_sse(&mut stream);
            if index == 0 {
                send_event(
                    &mut stream,
                    json!({"choices":[{"finish_reason":"tool_calls","delta":{"tool_calls":[{
                        "index":0,"id":"search_call","type":"function",
                        "function":{"name":"web_search","arguments":r#"{"query":"working search","limit":2}"#}
                    }]}}]}),
                );
                write!(stream, "data: [DONE]\n\n").unwrap();
            } else if index == 2 {
                assert!(body["tools"].as_array().unwrap().iter()
                    .any(|tool| tool["function"]["name"] == "exec"));
                send_event(
                    &mut stream,
                    json!({"choices":[{"finish_reason":"tool_calls","delta":{"tool_calls":[{
                        "index":0,"id":"search_script","type":"function",
                        "function":{"name":"exec","arguments":json!({
                            "title":"Search and return only the title",
                            "code":"const result = await tools.web_search({query:'working search', limit:2}); return result.results[0].title;"
                        }).to_string()}
                    }]}}]}),
                );
                write!(stream, "data: [DONE]\n\n").unwrap();
            } else {
                if index == 1 {
                    let result = body["messages"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .find(|msg| msg["role"] == "tool")
                        .unwrap();
                    let result: Value =
                        serde_json::from_str(result["content"].as_str().unwrap()).unwrap();
                    assert_eq!(result["results"][0]["url"], format!("{link}#details"));
                    assert!(
                        result["results"][0]["snippet"]
                            .as_str()
                            .unwrap()
                            .contains("[已隐藏]")
                    );
                } else if index == 3 {
                    let output = body["messages"].as_array().unwrap().iter()
                        .find(|msg| msg["role"] == "tool").unwrap()["content"].as_str().unwrap();
                    assert!(output.contains("Lookup"), "{output}");
                    assert!(!output.contains(link), "{output}");
                }
                send_answer(&mut stream, Protocol::Chat);
            }
        }
    });
    let runtime = Runtime::new(home, Some(database.clone()));
    let rpc = |method: &str, params: Value| {
        let response = dispatch(&runtime, method, params).response.unwrap();
        assert!(response["error"].is_null(), "{response}");
        response["result"].clone()
    };
    assert_eq!(rpc("search/list", json!({}))["engines"], json!([]));
    assert!(!database.exists());
    std::fs::create_dir_all(database.parent().unwrap()).unwrap();
    let db = rusqlite::Connection::open(&database).unwrap();
    db.execute_batch(
        "CREATE TABLE search_engine_configs (
      id INTEGER PRIMARY KEY AUTOINCREMENT, provider TEXT NOT NULL, name TEXT NOT NULL,
      base_url TEXT NOT NULL, api_key TEXT, enabled NUMERIC NOT NULL DEFAULT false,
      created_at DATETIME, updated_at DATETIME);",
    )
    .unwrap();
    db.execute(
        "INSERT INTO search_engine_configs VALUES (?,?,?, ?,?, false,'2026-01-01 00:00:00','2026-01-01 00:00:00')",
        rusqlite::params![10, "serpapi", "Legacy", format!("{search_url}/proxy?engine=bing&api_key=discard"), key],
    ).unwrap();
    let legacy = rpc("search/list", json!({}));
    assert_eq!(legacy["engines"][0]["id"], 10);
    assert_eq!(legacy["engines"][0]["apiKeySet"], true);
    assert!(!legacy.to_string().contains(key));
    let iqs = rpc(
        "search/create",
        json!({
            "provider":"aliyun-iqs","baseUrl":format!("{search_url}/search/unified"),"apiKey":format!("bearer {key}")
        }),
    );
    let active = rpc(
        "search/create",
        json!({
            "provider":"tavily","enabled":true,"baseUrl":search_url,"apiKey":key
        }),
    );
    let stored: String = db
        .query_row(
            "SELECT api_key FROM search_engine_configs WHERE id=?",
            [active["id"].as_i64().unwrap()],
            |row| row.get(0),
        )
        .unwrap();
    assert!(stored.starts_with("enc:v1:"));
    assert!(!stored.contains(key));
    let renamed = rpc("search/update", json!({"id":active["id"],"name":"Primary"}));
    assert_eq!(renamed["name"], "Primary");
    assert_eq!(renamed["apiKeySet"], true);
    for (id, provider) in [(json!(10), "serpapi"), (iqs["id"].clone(), "aliyun-iqs")] {
        let frame = json!({"jsonrpc":"2.0","id":1,"method":"search/test","params":{"id":id,"query":"probe"}});
        let response = runtime
            .search_probe_request(frame.to_string().as_bytes())
            .unwrap()
            .await;
        assert_eq!(response["result"]["provider"], provider, "{response}");
        assert_eq!(response["result"]["results"][0]["snippet"], "Summary");
        assert_eq!(response["result"]["results"][0]["url"], link);
    }
    let session = rpc(
        "session/start",
        json!({
            "model":{"model":"fixture","baseUrl":model_url,"apiProtocol":"chat-completions"}
        }),
    )["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    let code_session = rpc(
        "session/start",
        json!({
            "codeMode":true,
            "model":{"model":"fixture","baseUrl":model_url,"apiProtocol":"chat-completions"}
        }),
    )["sessionId"].as_str().unwrap().to_owned();
    let events = Arc::new(Mutex::new(Vec::<Value>::new()));
    for (index, target) in [&session, &code_session, &session].into_iter().enumerate() {
        if index == 2 {
            let cleared = rpc("search/update", json!({"id":active["id"],"apiKey":""}));
            assert_eq!(cleared["apiKeySet"], false);
            rpc("search/delete", json!({"id":active["id"]}));
        }
        let turn = dispatch(
            &runtime,
            "turn/start",
            json!({"sessionId":target,"text":"Do a search"}),
        );
        assert!(turn.response.unwrap()["error"].is_null());
        let captured = events.clone();
        tokio::time::timeout(
            Duration::from_secs(5),
            turn.pending
                .unwrap()
                .run(Arc::new(move |event| captured.lock().unwrap().push(event))),
        )
        .await
        .unwrap();
    }
    let sources = |items: Vec<Value>, tool: &str| {
        items
            .iter()
            .find(|item| item["toolName"] == tool && item["sources"].is_array())
            .unwrap()["sources"]
            .clone()
    };
    for (target, tool) in [(&session, "web_search"), (&code_session, "exec")] {
        let history = rpc("session/history", json!({"sessionId":target}));
        let live = sources(
            events.lock().unwrap().iter()
                .filter(|event| event["params"]["sessionId"] == *target)
                .map(|event| event["params"]["item"].clone())
                .collect(),
            tool,
        );
        assert_eq!(live[0]["url"], link);
        assert_eq!(live, sources(history["items"].as_array().unwrap().clone(), tool));
    }
    search_fixture.join().unwrap();
    model_fixture.join().unwrap();
}

#[tokio::test]
async fn desktop_skills_preserve_legacy_state_and_load_only_enabled_skills() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("user");
    let project = temp.path().join("project");
    let app = home.join(".aiclaw");
    let own = home.join(".agents/skills/report");
    let external = home.join(".codex/skills/disabled");
    let project_skill = project.join(".claude/skills/project");
    for dir in [&own, &external, &project_skill, &app] {
        std::fs::create_dir_all(dir).unwrap();
    }
    std::fs::write(own.join("SKILL.md"), "---\r\nname: report\r\ndescription: >\r\n  Prepare the\r\n  report\r\n---\r\nReport instruction fixture").unwrap();
    std::fs::write(own.join("template.txt"), "Fixture report template").unwrap();
    std::fs::write(
        external.join("SKILL.md"),
        "---\nname: disabled\n---\nNever expose disabled fixture",
    )
    .unwrap();
    std::fs::write(
        project_skill.join("SKILL.md"),
        "---\nname: project\n---\nProject instruction fixture",
    )
    .unwrap();
    std::fs::write(
        app.join("skills-disabled.json"),
        json!([external]).to_string(),
    )
    .unwrap();
    std::fs::write(
        temp.path().join("outside.txt"),
        "Not an allowed skill resource",
    )
    .unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(temp.path().join("outside.txt"), own.join("linked.txt")).unwrap();
    let plugin_skill = temp.path().join("bundle/skills/plugin-report");
    std::fs::create_dir_all(&plugin_skill).unwrap();
    std::fs::write(plugin_skill.join("SKILL.md"),
        "---\nname: plugin-report\ndescription: Fixture plugin skill\n---\nPlugin instruction fixture").unwrap();
    let db_path = legacy_plugin_db(temp.path());
    let db = rusqlite::Connection::open(&db_path).unwrap();
    db.execute(
        "UPDATE plugins SET install_dir=?1 WHERE uuid='example'",
        [temp.path().join("bundle").to_str().unwrap()],
    )
    .unwrap();
    db.execute(
        "INSERT INTO skills (name,plugin_uuid,install_dir,enabled) VALUES
          ('plugin-report','example',?1,1),('outside-report','example',?2,1)",
        [plugin_skill.to_str().unwrap(), external.to_str().unwrap()],
    )
    .unwrap();
    drop(db);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
    let fixture = thread::spawn(move || {
        for index in 0..3 {
            let (mut stream, _) = listener.accept().unwrap();
            let input = request_body(&stream);
            let encoded = input.to_string();
            assert!(!encoded.contains("Never expose disabled fixture"));
            start_sse(&mut stream);
            match index {
                0 => {
                    let messages = input["messages"].as_array().unwrap();
                    assert!(
                        messages[0]["content"]
                            .as_str()
                            .unwrap()
                            .contains("Prepare the report")
                    );
                    assert!(messages[0]["content"].as_str().unwrap().contains("project"));
                    assert!(messages[0].to_string().contains("Fixture plugin skill"));
                    let skill = input["tools"].as_array().unwrap().iter()
                        .find(|tool| tool["function"]["name"] == "load_skill").unwrap();
                    let names = skill["function"]["parameters"]["properties"]["name"]["enum"].as_array().unwrap();
                    assert!(names.iter().any(|name| name == "project"));
                    assert!(!names.iter().any(|name| name == "outside-report"));
                    assert!(
                        messages
                            .last()
                            .unwrap()
                            .to_string()
                            .contains("Report instruction fixture")
                    );
                    assert!(
                        !messages
                            .last()
                            .unwrap()
                            .to_string()
                            .contains("Project instruction fixture")
                    );
                    let mut calls = vec![
                        ("load_skill", json!({"name":"project"})),
                        ("load_skill", json!({"name":"plugin-report"})),
                        (
                            "read_skill_file",
                            json!({"name":"report","path":"template.txt"}),
                        ),
                        (
                            "read_skill_file",
                            json!({"name":"report","path":"../outside.txt"}),
                        ),
                    ];
                    if cfg!(unix) {
                        calls.push((
                            "read_skill_file",
                            json!({"name":"report","path":"linked.txt"}),
                        ));
                    }
                    let calls: Vec<_> = calls
                        .into_iter()
                        .enumerate()
                        .map(|(index, (name, arguments))| {
                            json!({
                                "index":index,"id":format!("skill_{index}"),"type":"function",
                                "function":{"name":name,"arguments":arguments.to_string()}
                            })
                        })
                        .collect();
                    send_event(
                        &mut stream,
                        json!({"choices":[{"finish_reason":"tool_calls","delta":{"tool_calls":calls}}]}),
                    );
                    write!(stream, "data: [DONE]\n\n").unwrap();
                }
                1 => {
                    let messages = input["messages"].as_array().unwrap();
                    let results: Vec<_> = messages
                        .iter()
                        .filter(|message| message["role"] == "tool")
                        .map(|message| message["content"].as_str().unwrap())
                        .collect();
                    assert!(results[0].contains("Project instruction fixture"));
                    assert!(results[1].contains("Plugin instruction fixture"));
                    assert_eq!(results[2], "Fixture report template");
                    assert!(results[3].starts_with("错误："));
                    if cfg!(unix) {
                        assert!(results[4].starts_with("错误："));
                    }
                    assert!(!encoded.contains("Not an allowed skill resource"));
                    send_answer(&mut stream, Protocol::Chat);
                }
                _ => {
                    let messages = input["messages"].as_array().unwrap();
                    assert!(
                        !messages
                            .last()
                            .unwrap()
                            .to_string()
                            .contains("Report instruction fixture")
                    );
                    assert!(!messages[0].to_string().contains("Prepare the report"));
                    assert!(!messages[0].to_string().contains("Fixture plugin skill"));
                    send_answer(&mut stream, Protocol::Chat);
                }
            }
        }
    });
    let runtime = Runtime::new(temp.path().join("agent"), Some(db_path))
        .with_desktop_mail()
        .with_skills(home, app.clone());
    let rpc = |method: &str, payload: Value| {
        let response = dispatch(&runtime, method, payload).response.unwrap();
        assert!(response["error"].is_null(), "{response}");
        response["result"].clone()
    };
    let start = rpc(
        "session/start",
        json!({"workdir":project,
        "model":{"model":"fixture","baseUrl":endpoint,"apiProtocol":"chat-completions"}}),
    );
    let session = start["sessionId"].as_str().unwrap();
    let listed = rpc("skills/list", json!({"sessionId":session}));
    let listed = listed.as_array().unwrap();
    assert!(
        listed
            .iter()
            .any(|item| item["name"] == "disabled" && item["enabled"] == false)
    );
    assert!(
        listed
            .iter()
            .any(|item| item["name"] == "project" && item["source"] == "项目")
    );
    assert!(
        listed
            .iter()
            .any(|item| item["name"] == "report" && item["description"] == "Prepare the report")
    );
    let plugin = listed
        .iter()
        .find(|item| item["name"] == "plugin-report")
        .unwrap();
    assert_eq!(plugin["source"], "插件 · Fixture plugin");
    assert_eq!(plugin["writable"], false);
    assert_eq!(
        listed
            .iter()
            .filter(|item| item["source"] == plugin["source"])
            .count(),
        1
    );
    let plugin_list = rpc("plugin/list", json!({}));
    assert_eq!(plugin_list["plugins"][1]["uuid"], "example");
    assert_eq!(plugin_list["plugins"][1]["skills"], 2);
    let removal = dispatch(
        &runtime,
        "skills/remove",
        json!({"id":external,"sessionId":session}),
    )
    .response
    .unwrap();
    assert!(removal["error"].is_object());
    assert!(external.join("SKILL.md").exists());

    for index in 0..2 {
        if index == 1 {
            rpc("plugin/toggle", json!({"uuid":"example","enabled":false}));
            let contributions = rpc("plugin/contributions", json!({}));
            assert_eq!(contributions["skills"], json!([]));
            rpc(
                "skills/toggle",
                json!({"id":"report","enabled":false,"sessionId":session}),
            );
            assert!(!own.join(".disabled").exists());
        }
        let turn = dispatch(
            &runtime,
            "turn/start",
            json!({"sessionId":session,"text":"$report please"}),
        );
        assert!(turn.response.unwrap()["error"].is_null());
        tokio::time::timeout(
            Duration::from_secs(6),
            turn.pending.unwrap().run(Arc::new(|_| {})),
        )
        .await
        .unwrap();
    }
    let history = rpc("session/history", json!({"sessionId":session}));
    assert!(!history.to_string().contains("Report instruction fixture"));
    rpc("skills/remove", json!({"id":"report","sessionId":session}));
    assert!(!own.exists());
    assert!(external.exists());
    fixture.join().unwrap();
}

#[tokio::test]
async fn mobile_imported_skills_follow_settings_in_an_existing_chat() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("private");
    let imported = home.join("skills/skill-local");
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&imported).unwrap();
    std::fs::create_dir(&workspace).unwrap();
    std::fs::write(
        imported.join("SKILL.md"),
        "---\nname: mobile-report\ndescription: Format the report\n---\nUse the mobile report format.\n",
    )
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let fixture = thread::spawn(move || {
        for phase in 0..3 {
            let (mut stream, _) = listener.accept().unwrap();
            let body = request_body(&stream);
            let messages = body["messages"].as_array().unwrap();
            let system = messages[0]["content"].as_str().unwrap();
            let has_load = body["tools"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|tool| tool["function"]["name"] == "load_skill");
            assert_eq!(system.contains("Format the report"), phase < 2);
            assert_eq!(has_load, phase < 2);
            start_sse(&mut stream);
            if phase == 0 {
                send_event(
                    &mut stream,
                    json!({"choices":[{"finish_reason":"tool_calls","delta":{
                        "tool_calls":[{"index":0,"id":"imported-skill","type":"function","function":{
                            "name":"load_skill","arguments":"{\"name\":\"mobile-report\"}"
                        }}]
                    }}]}),
                );
                write!(stream, "data: [DONE]\n\n").unwrap();
            } else {
                if phase == 1 {
                    assert!(messages.iter().any(|message| {
                        message["role"] == "tool"
                            && message["content"]
                                .as_str()
                                .unwrap()
                                .contains("Use the mobile report format.")
                    }));
                }
                send_answer(&mut stream, Protocol::Chat);
            }
        }
    });
    let runtime = Runtime::new(home.clone(), None).with_protected_paths(vec![home]);
    let start = dispatch(
        &runtime,
        "session/start",
        json!({
            "workdir":workspace, "model":{"model":"fixture","baseUrl":base_url},
            "skillDirs":[imported],
        }),
    )
    .response
    .unwrap();
    let session = start["result"]["sessionId"].as_str().unwrap();
    for (phase, text) in ["Use the report skill", "The skill is now off"]
        .into_iter()
        .enumerate()
    {
        if phase == 1 {
            let resume = dispatch(
                &runtime,
                "session/resume",
                json!({
                    "sessionId":session,"refresh":{"skillDirs":[]}
                }),
            )
            .response
            .unwrap();
            assert!(resume["error"].is_null(), "{resume}");
        }
        let turn = dispatch(
            &runtime,
            "turn/start",
            json!({"sessionId":session,"text":text}),
        );
        let response = turn.response.unwrap();
        assert!(response["error"].is_null(), "{response}");
        tokio::time::timeout(
            Duration::from_secs(6),
            turn.pending.unwrap().run(Arc::new(|_| {})),
        )
        .await
        .unwrap();
    }
    fixture.join().unwrap();
}

#[tokio::test]
async fn desktop_memory_updates_prompt_and_protects_global_writes() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("old-desktop/agent-home");
    let app_dir = temp.path().join("user/.aiclaw");
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        home.parent().unwrap().join("memory.md"),
        "Legacy global fixture\n",
    )
    .unwrap();
    let global = app_dir.join("memory.md");
    let project = workspace.join(".aiclaw/memory.md");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let fixture = thread::spawn(move || {
        for phase in 0..4 {
            let (mut stream, _) = listener.accept().unwrap();
            let body = request_body(&stream);
            let messages = body["messages"].as_array().unwrap();
            let prompt = messages[0]["content"].as_str().unwrap();
            assert!(!prompt.contains("Legacy global fixture"));
            assert!(!prompt.contains("Stale saved system memory"));
            assert!(prompt.contains("Original system preamble"));
            assert!(prompt.contains("Keep the user instruction"));
            if phase < 2 {
                assert!(prompt.contains("Edited global fixture"));
                assert!(prompt.contains("Project memory fixture"));
            }
            start_sse(&mut stream);
            let calls = match phase {
                0 => Some(vec![
                    ("workspace_auto", json!({"text":"Remembered project fact"})),
                    (
                        "global_declined",
                        json!({"scope":"global","text":"Declined global fact"}),
                    ),
                ]),
                1 => {
                    let tools: Vec<_> = messages
                        .iter()
                        .filter(|message| message["role"] == "tool")
                        .collect();
                    assert!(tools[0]["content"].as_str().unwrap().contains("已记进"));
                    assert!(tools[1]["content"].as_str().unwrap().contains("用户拒绝"));
                    None
                }
                2 => {
                    assert!(prompt.contains("Refreshed global fixture"));
                    assert!(prompt.contains("Remembered project fact"));
                    Some(vec![(
                        "global_approved",
                        json!({"scope":"global","text":"Approved global fact"}),
                    )])
                }
                _ => {
                    assert!(
                        messages.last().unwrap()["content"]
                            .as_str()
                            .unwrap()
                            .contains("已记住")
                    );
                    None
                }
            };
            if let Some(calls) = calls {
                let calls: Vec<_> = calls.into_iter().enumerate().map(|(index, (id,args))| json!({
                    "index":index,"id":id,"type":"function","function":{"name":"remember","arguments":args.to_string()}
                })).collect();
                send_event(
                    &mut stream,
                    json!({"choices":[{"finish_reason":"tool_calls","delta":{"tool_calls":calls}}]}),
                );
                write!(stream, "data: [DONE]\n\n").unwrap();
            } else {
                send_answer(&mut stream, Protocol::Chat);
            }
        }
    });
    let runtime = Runtime::new(home.clone(), Some(app_dir.join("aiclaw.db")));
    let rpc = |method: &str, params: Value| dispatch(&runtime, method, params).response.unwrap();
    let session = rpc("session/start", json!({
        "workdir":workspace,"approvalPolicy":"on-write","instructions":"Keep the user instruction","model":{"model":"fixture","baseUrl":base_url}
    }))["result"]["sessionId"].as_str().unwrap().to_owned();
    rusqlite::Connection::open(home.join("sessions.db")).unwrap().execute(
        "UPDATE sessions SET messages=? WHERE id=?",
        rusqlite::params![json!([{
            "ID":"legacy-system","Role":"system",
            "Content":"Original system preamble\nLong-term memory about the user and the current work (saved in earlier chats):\nStale saved system memory\nKeep the user instruction"
        }]).to_string(), session],
    ).unwrap();
    let read =
        |scope: &str| rpc("memory/read", json!({"sessionId":session}))["result"][scope].clone();
    let save = |scope: &str, prior: &Value, replacement: &str| {
        rpc(
            "memory/save",
            json!({
                "sessionId":session,"scope":scope,"content":replacement,"expectedContent":prior["content"],"expectedExists":prior["exists"]
            }),
        )
    };
    let legacy = read("global");
    assert_eq!(legacy["content"], "Legacy global fixture\n");
    assert_eq!(legacy["exists"], true);
    assert_eq!(
        save("global", &legacy, "Edited global fixture\n")["result"]["exists"],
        true
    );
    assert!(save("global", &legacy, "stale")["error"].is_object());
    assert_eq!(read("workspace")["exists"], false);
    assert_eq!(
        save("workspace", &read("workspace"), "Project memory fixture\n")["result"]["exists"],
        true
    );
    assert!(save("workspace", &read("workspace"), &"z".repeat(32 * 1024 + 1))["error"].is_object());

    let source = temp.path().join("selected.md");
    std::fs::write(&source, "Imported example").unwrap();
    assert_eq!(
        runtime.memory_import(&source).unwrap()["content"],
        "Imported example"
    );
    assert!(runtime.memory_import(&app_dir.join("aiclaw.db")).is_err());

    let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
    let notify: Arc<dyn Fn(Value) + Send + Sync> = Arc::new(move |event| {
        let _ = sender.send(event);
    });
    for approve in [false, true] {
        if approve {
            assert!(
                !std::fs::read_to_string(&global)
                    .unwrap()
                    .contains("Declined global fact")
            );
            let prior = read("global");
            assert_eq!(
                save("global", &prior, "Refreshed global fixture\n")["result"]["exists"],
                true
            );
        }
        let turn = dispatch(
            &runtime,
            "turn/start",
            json!({"sessionId":session,"text":"Remember this"}),
        );
        assert!(turn.response.unwrap()["error"].is_null());
        let task = tokio::spawn(turn.pending.unwrap().run(notify.clone()));
        let confirmation = wait_event(&mut events, "approval/request").await;
        assert_eq!(confirmation["params"]["title"], "写入全局记忆");
        assert_eq!(
            confirmation["params"]["detail"],
            if approve {
                "Approved global fact"
            } else {
                "Declined global fact"
            }
        );
        if !approve {
            assert!(
                std::fs::read_to_string(&project)
                    .unwrap()
                    .contains("Remembered project fact")
            );
        }
        let reply = json!({"id":confirmation["id"],"result":{"approved":approve}});
        assert!(
            runtime
                .dispatch(reply.to_string().as_bytes())
                .response
                .is_none()
        );
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
    }
    assert!(
        std::fs::read_to_string(&global)
            .unwrap()
            .contains("Approved global fact")
    );
    assert_eq!(
        std::fs::read_to_string(home.parent().unwrap().join("memory.md")).unwrap(),
        "Legacy global fixture\n"
    );

    #[cfg(unix)]
    {
        std::fs::remove_file(&project).unwrap();
        std::os::unix::fs::symlink(&source, &project).unwrap();
        assert!(
            read("workspace")["error"]
                .as_str()
                .is_some_and(|error| !error.is_empty())
        );
        assert!(
            save(
                "workspace",
                &json!({"content":"Imported example","exists":true}),
                "escape"
            )["error"]
                .is_object()
        );
        assert_eq!(std::fs::read_to_string(source).unwrap(), "Imported example");
    }
    fixture.join().unwrap();
}

#[tokio::test]
async fn desktop_image_generation_uses_separate_role_and_persists_preview() {
    use base64::{Engine, engine::general_purpose::STANDARD};

    const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+s2ZsAAAAASUVORK5CYII=";
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("app/aiclaw.db");
    let workspace = temp.path().join("workspace");
    let model = TcpListener::bind("127.0.0.1:0").unwrap();
    let image = TcpListener::bind("127.0.0.1:0").unwrap();
    let model_url = format!("http://{}/v1", model.local_addr().unwrap());
    let image_url = format!("http://{}/v1", image.local_addr().unwrap());
    let (sent_tx, sent_rx) = mpsc::channel();
    let (release_late, wait_for_stop) = mpsc::channel();
    let picture = thread::spawn(move || {
        let (mut stream, _) = image.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(4)))
            .unwrap();
        let (header, body) = http_fixture_request(&stream).unwrap();
        assert!(header.starts_with("POST /v1/images/generations HTTP"));
        assert!(header.lines().any(|line| line.eq_ignore_ascii_case("authorization: Bearer fixture-image-secret")));
        assert_eq!(
            body,
            json!({"model":"image-fixture","prompt":"Approved picture","size":"1024x1024","n":1})
        );
        sent_tx.send(()).unwrap();
        let reply = json!({"data":[{"b64_json":PNG}]});
        return_http(
            &mut stream,
            "200 OK",
            "application/json",
            &[],
            &reply.to_string(),
        );
        let (mut stream, _) = image.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(4)))
            .unwrap();
        let (_, body) = http_fixture_request(&stream).unwrap();
        assert_eq!(body["prompt"], "Stopped picture");
        sent_tx.send(()).unwrap();
        wait_for_stop.recv_timeout(Duration::from_secs(4)).unwrap();
        // Upstream may finish after Stop. That must not produce another local file.
        let _ = write!(
            &mut stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
            reply.to_string().len()
        );
    });
    let dialogue = thread::spawn(move || {
        for index in 0..5 {
            let (mut stream, _) = model.accept().unwrap();
            let request = request_body(&stream);
            assert!(!request.to_string().contains("fixture-image-secret"));
            assert!(
                request["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|tool| tool["function"]["name"] == "generate_image")
            );
            start_sse(&mut stream);
            if index % 2 == 0 {
                let prompt = match index {
                    0 => "Declined picture",
                    2 => "Approved picture",
                    _ => "Stopped picture",
                };
                send_event(
                    &mut stream,
                    json!({"choices":[{"finish_reason":"tool_calls","delta":{"tool_calls":[{
                        "index":0,"id":format!("image_{index}"),"type":"function",
                        "function":{"name":"generate_image","arguments":json!({"prompt":prompt,"size":"1024x1024"}).to_string()}
                    }]}}]}),
                );
                write!(stream, "data: [DONE]\n\n").unwrap();
            } else {
                let messages = request["messages"].as_array().unwrap();
                if index == 1 {
                    assert!(
                        messages.last().unwrap()["content"]
                            .as_str()
                            .unwrap()
                            .contains("用户拒绝")
                    );
                } else {
                    assert_eq!(
                        messages.last().unwrap()["content"][1]["image_url"]["url"],
                        format!("data:image/png;base64,{PNG}")
                    );
                    assert!(
                        messages[messages.len() - 2]["content"]
                            .as_str()
                            .unwrap()
                            .contains("generated/image-")
                    );
                }
                send_answer(&mut stream, Protocol::Chat);
            }
        }
    });
    let runtime = Runtime::new(temp.path().join("host/agent-home"), Some(db));
    runtime.set_desktop_policy("auto").unwrap();
    let rpc = |method: &str, params: Value| {
        let reply = dispatch(&runtime, method, params).response.unwrap();
        assert!(reply["error"].is_null(), "{reply}");
        reply["result"].clone()
    };
    let provider = rpc(
        "provider/create",
        json!({
            "name":"Separate image role","type":"openai-compatible","baseUrl":image_url,
            "apiKey":"fixture-image-secret","enabled":true
        }),
    );
    runtime.set_desktop_roles(Some(
        json!({"image":{"providerId":provider["id"],"model":"image-fixture"}}),
    ));
    let session = rpc(
        "session/start",
        json!({
            "workdir":workspace,"model":{"model":"dialogue","baseUrl":model_url,
            "apiProtocol":"chat-completions","capabilities":{"vision":"supported"}}
        }),
    )["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();

    let (events_tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    let notify: Arc<dyn Fn(Value) + Send + Sync> = Arc::new(move |value| {
        let _ = events_tx.send(value);
    });
    for approve in [false, true] {
        let turn = dispatch(
            &runtime,
            "turn/start",
            json!({"sessionId":session,"text":"Draw an image"}),
        );
        assert!(turn.response.unwrap()["error"].is_null());
        let task = tokio::spawn(turn.pending.unwrap().run(notify.clone()));
        let request = wait_event(&mut events, "approval/request").await;
        assert_eq!(request["params"]["title"], "用 image-fixture 生成图片");
        assert!(!workspace.join("generated").exists());
        assert!(sent_rx.try_recv().is_err());
        let reply = json!({"id":request["id"],"result":{"approved":approve}});
        assert!(
            runtime
                .dispatch(reply.to_string().as_bytes())
                .response
                .is_none()
        );
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
    }
    assert!(sent_rx.try_recv().is_ok());
    let turn = dispatch(
        &runtime,
        "turn/start",
        json!({"sessionId":session,"text":"Draw another image"}),
    );
    let running = tokio::spawn(turn.pending.unwrap().run(notify.clone()));
    let request = wait_event(&mut events, "approval/request").await;
    let reply = json!({"id":request["id"],"result":{"approved":true}});
    assert!(
        runtime
            .dispatch(reply.to_string().as_bytes())
            .response
            .is_none()
    );
    tokio::task::spawn_blocking(move || sent_rx.recv_timeout(Duration::from_secs(4)).unwrap())
        .await
        .unwrap();
    rpc("turn/interrupt", json!({"sessionId":session}));
    tokio::time::timeout(Duration::from_secs(4), running)
        .await
        .unwrap()
        .unwrap();
    release_late.send(()).unwrap();
    assert_eq!(
        std::fs::read_dir(workspace.join("generated"))
            .unwrap()
            .count(),
        1
    );
    let history = rpc("session/history", json!({"sessionId":session}));
    let artifact = history["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["toolName"] == "generate_image")
        .find_map(|item| item["artifacts"][0].as_str())
        .unwrap();
    assert!(artifact.starts_with("generated/image-"));
    assert_eq!(
        std::fs::read(workspace.join(artifact)).unwrap(),
        STANDARD.decode(PNG).unwrap()
    );
    let media = rpc("files/media", json!({"sessionId":session,"path":artifact}));
    assert!(
        media
            .to_string()
            .contains(&format!("data:image/png;base64,{PNG}"))
    );
    assert!(!history.to_string().contains(PNG));
    picture.join().unwrap();
    dialogue.join().unwrap();
}

#[tokio::test]
async fn desktop_voice_transcribes_recording_and_attachments_and_saves_approved_speech() {
    use base64::{Engine, engine::general_purpose::STANDARD};

    const WAV: &[u8] = b"RIFF\x26\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x80\x3e\0\0\0\x7d\0\0\x02\0\x10\0data\x02\0\0\0\0\0";
    const M4A: &[u8] = b"\0\0\0\x14ftypM4A \0\0\0\0M4A ";
    const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+s2ZsAAAAASUVORK5CYII=";
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("agent");
    let workspace = temp.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let fixture = thread::spawn(move || {
        for index in 0..7 {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(4)))
                .unwrap();
            let (head, bytes) = http_fixture_raw_request(&stream).unwrap();
            if index < 2 || index == 6 {
                assert!(head.starts_with("POST /v1/audio/transcriptions HTTP"));
                assert!(
                    head.to_ascii_lowercase()
                        .contains("authorization: bearer fixture-audio-secret")
                );
                assert!(
                    head.to_ascii_lowercase()
                        .contains("content-type: multipart/form-data; boundary=")
                );
                let (recording, model, mime, text) = match index {
                    0 => (WAV, "stt-fixture", "audio/wav", "typed into the draft"),
                    1 => (
                        WAV,
                        "stt-fixture",
                        "audio/wav",
                        "speech from the attachment",
                    ),
                    _ => (
                        M4A,
                        "mobile-dictation",
                        "audio/mp4",
                        "mobile recorded draft",
                    ),
                };
                assert!(
                    bytes
                        .windows(recording.len())
                        .any(|window| window == recording)
                );
                let form = String::from_utf8_lossy(&bytes);
                assert!(form.contains(model));
                assert!(form.contains(mime));
                return_http(
                    &mut stream,
                    "200 OK",
                    "application/json",
                    &[],
                    &json!({"text":text}).to_string(),
                );
                continue;
            }
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            if index == 3 {
                assert!(head.starts_with("POST /v1/audio/speech HTTP"));
                assert!(
                    head.to_ascii_lowercase()
                        .contains("authorization: bearer fixture-audio-secret")
                );
                assert_eq!(
                    body,
                    json!({"input":"Play this","model":"tts-fixture","response_format":"mp3","voice":"alloy"})
                );
                return_http(&mut stream, "200 OK", "audio/mpeg", &[], "ID3fixture-audio");
                continue;
            }
            assert!(head.starts_with("POST /v1/chat/completions HTTP"));
            assert!(!head.to_ascii_lowercase().contains("fixture-audio-secret"));
            let messages = body["messages"].as_array().unwrap();
            let user = messages.iter().find(|item| item["role"] == "user").unwrap();
            assert!(
                user["content"]
                    .to_string()
                    .contains("speech from the attachment")
            );
            assert!(user["content"].to_string().contains("image_url"));
            if index == 4 {
                assert!(messages.iter().any(|item| item["role"] == "tool"
                    && item["content"].to_string().contains("generated/speech-")));
            }
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            if index == 2 {
                for event in [
                    json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"speech","type":"function","function":{"name":"speak","arguments":"{\"text\":\"Play this\"}"}}]}}]}),
                    json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
                ] {
                    writeln!(stream, "data: {event}\n").unwrap();
                }
                writeln!(stream, "data: [DONE]\n").unwrap();
            } else {
                send_answer(&mut stream, Protocol::Chat);
            }
        }
    });
    let runtime =
        Runtime::new(home, Some(temp.path().join("app/aiclaw.db"))).with_desktop_configuration();
    runtime.set_desktop_policy("auto").unwrap();
    let rpc = |method: &str, params: Value| {
        let response = dispatch(&runtime, method, params).response.unwrap();
        assert!(response["error"].is_null(), "{response}");
        response["result"].clone()
    };
    let provider = rpc(
        "provider/create",
        json!({
            "name":"Audio fixture","type":"openai-compatible","baseUrl":url,
            "apiKey":"fixture-audio-secret","enabled":true
        }),
    );
    runtime.set_desktop_roles(Some(json!({
        "stt":{"providerId":provider["id"],"model":"stt-fixture"},
        "tts":{"providerId":provider["id"],"model":"tts-fixture"}
    })));
    assert!(runtime.stage_audio("fake.wav", "bm90IGF1ZGlv").is_err());
    assert_eq!(
        runtime.transcribe_voice(WAV.to_vec()).await.unwrap(),
        "typed into the draft"
    );
    let frame = json!({"jsonrpc":"2.0","id":1,"method":"audio/stage",
        "params":{"name":"recording.wav","data":STANDARD.encode(WAV)}});
    let response = runtime.background_request(frame.to_string().as_bytes(), Arc::new(|_| {}))
        .unwrap().await;
    let token = response["result"]["token"].as_str().unwrap();
    let session = rpc(
        "session/start",
        json!({
            "workdir":workspace,"model":{"model":"dialogue","baseUrl":url,
            "apiProtocol":"chat-completions","capabilities":{"vision":"supported"}}
        }),
    )["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();

    let turn = dispatch(
        &runtime,
        "turn/start",
        json!({
            "sessionId":session,"text":"Read the voice message aloud","images":[PNG],"audioPaths":[token]
        }),
    );
    assert!(turn.response.unwrap()["error"].is_null());
    let (send, mut events) = tokio::sync::mpsc::unbounded_channel();
    let notify: Arc<dyn Fn(Value) + Send + Sync> = Arc::new(move |value| {
        let _ = send.send(value);
    });
    let running = tokio::spawn(turn.pending.unwrap().run(notify.clone()));
    let approval = wait_event(&mut events, "approval/request").await;
    assert_eq!(approval["params"]["title"], "用 tts-fixture 合成语音");
    assert!(!workspace.join("generated").exists());
    let reply = json!({"id":approval["id"],"result":{"approved":true}});
    assert!(
        runtime
            .dispatch(reply.to_string().as_bytes())
            .response
            .is_none()
    );
    tokio::time::timeout(Duration::from_secs(5), running)
        .await
        .unwrap()
        .unwrap();
    let mut generated = std::fs::read_dir(workspace.join("generated")).unwrap();
    let file = generated.next().unwrap().unwrap().file_name();
    assert!(generated.next().is_none());
    let media = rpc(
        "files/media",
        json!({"sessionId":session,"path":format!("generated/{}", file.to_string_lossy())}),
    );
    assert_eq!(media["kind"], "audio");
    assert_eq!(
        media["dataUrl"],
        format!(
            "data:audio/mpeg;base64,{}",
            STANDARD.encode("ID3fixture-audio")
        )
    );
    let next = dispatch(
        &runtime,
        "turn/start",
        json!({"sessionId":session,"text":"What did I send?"}),
    );
    assert!(next.response.unwrap()["error"].is_null());
    tokio::time::timeout(Duration::from_secs(5), next.pending.unwrap().run(notify))
        .await
        .unwrap();
    let provider_id = provider["id"].as_i64().unwrap();
    assert!(
        runtime
            .transcribe_mobile_voice(&STANDARD.encode(WAV), provider_id, "mobile-dictation")
            .await
            .is_err()
    );
    assert_eq!(
        runtime
            .transcribe_mobile_voice(&STANDARD.encode(M4A), provider_id, "mobile-dictation")
            .await
            .unwrap(),
        "mobile recorded draft"
    );
    fixture.join().unwrap();
}

#[tokio::test]
async fn desktop_thread_mentions_read_legacy_and_new_history_without_expanding_the_prompt() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("agent");
    let runtime = Runtime::new(home.clone(), None);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let rpc = |method, params| {
        let response = dispatch(&runtime, method, params).response.unwrap();
        assert!(response["error"].is_null(), "{response}");
        response["result"].clone()
    };
    let new_session = || {
        rpc(
            "session/start",
            json!({"model":{"model":"fixture","baseUrl":url,"apiProtocol":"chat-completions"}}),
        )["sessionId"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let source = new_session();
    let target = new_session();
    let recent = new_session();
    let connection = rusqlite::Connection::open(home.join("sessions.db")).unwrap();
    let content = json!([
        {"ID":"older","Role":"user","Content":"This is injected context","Shown":{"Text":"Older question"}},
        {"Role":"assistant","Content":"Older answer","ToolCalls":[{"id":"file","name":"read_file","arguments":"{\"path\":\"notes.txt\"}"}]},
        {"Role":"tool","ToolCallID":"file","Content":"tool data marker"},
        {"Role":"user","Content":"hidden context","Shown":{"Hidden":true}},
        {"ID":"recent","Role":"user","Content":"Recent question"},
        {"Role":"assistant","Content":"Recent answer","ToolCalls":[{"id":"file","name":"read_file","arguments":"{\"path\":\"recent.txt\"}"}]},
        {"Role":"tool","ToolCallID":"file","Content":"recent tool data marker"}
    ]);
    connection
        .execute(
            "UPDATE sessions SET messages=? WHERE id=?",
            (content.to_string(), &source),
        )
        .unwrap();
    drop(connection);
    rpc(
        "session/rename",
        json!({"sessionId":source,"title":"周报[草稿]"}),
    );
    rpc(
        "session/archive",
        json!({"sessionId":source,"archived":true}),
    );

    let text = "总结 @周报[草稿]";
    let refs = json!([{"id":source,"title":"周报[草稿]"}]);
    let fixture_source = source.clone();
    let fixture_recent = recent.clone();
    let fixture = thread::spawn(move || {
        for round in 0..3 {
            let (mut stream, _) = listener.accept().unwrap();
            let body = request_body(&stream);
            let messages = body["messages"].as_array().unwrap();
            let prompt = messages
                .iter()
                .find(|message| message["role"] == "user")
                .unwrap()["content"]
                .as_str()
                .unwrap();
            assert!(prompt.contains("read_thread"));
            assert!(prompt.contains(&format!("[@周报\\[草稿\\]](thread://{fixture_source})")));
            assert!(!prompt.contains("Recent answer") && !prompt.contains("Older answer"));
            if round > 0 {
                let returns: Vec<Value> = messages
                    .iter()
                    .filter(|message| message["role"] == "tool")
                    .map(|message| {
                        serde_json::from_str(message["content"].as_str().unwrap()).unwrap()
                    })
                    .collect();
                assert_eq!(returns[0]["thread"]["archived"], true);
                assert_eq!(returns[0]["thread"]["turnCount"], 2);
                assert_eq!(returns[0]["turns"][0]["user"], "Recent question");
                assert_eq!(returns[0]["turns"][0]["items"][0]["text"], "Recent answer");
                assert_eq!(returns[0]["turns"][0]["items"][1]["summary"], "recent.txt");
                assert!(returns[0]["turns"][0]["items"][1].get("output").is_none());
                assert_eq!(returns[0]["nextCursor"], "1");
                assert_eq!(returns[1]["threads"].as_array().unwrap().len(), 1);
                assert_eq!(returns[1]["threads"][0]["id"], fixture_recent);
                if round == 2 {
                    assert_eq!(returns[2]["turns"][0]["user"], "Older question");
                    assert_eq!(returns[2]["turns"][0]["items"][1]["summary"], "notes.txt");
                    assert_eq!(
                        returns[2]["turns"][0]["items"][1]["output"],
                        "tool data marker"
                    );
                    assert!(returns[2].get("nextCursor").is_none());
                    assert!(!returns[2].to_string().contains("hidden context"));
                }
            }
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            if round == 2 {
                send_answer(&mut stream, Protocol::Chat);
                continue;
            }
            let names = if round == 0 {
                vec![
                    (
                        "recent",
                        "read_thread",
                        json!({"threadId":fixture_source,"turnLimit":1}),
                    ),
                    ("list", "list_threads", json!({"limit":20})),
                ]
            } else {
                vec![(
                    "older",
                    "read_thread",
                    json!({"threadId":fixture_source,"cursor":"1","includeOutputs":true}),
                )]
            };
            for (index, (id, name, args)) in names.into_iter().enumerate() {
                let event = json!({"choices":[{"delta":{"tool_calls":[{"index":index,"id":id,"type":"function",
                    "function":{"name":name,"arguments":args.to_string()}}]}}]});
                writeln!(stream, "data: {event}\n").unwrap();
            }
            writeln!(
                stream,
                "data: {}\n",
                json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]})
            )
            .unwrap();
            writeln!(stream, "data: [DONE]\n").unwrap();
        }
    });
    let request = json!({"sessionId":target,"requestId":"same-id","text":text,"references":[
        {"id":target,"title":"本会话"}, refs[0], refs[0], {"id":"../invalid","title":"Invalid"}
    ]});
    let turn = dispatch(&runtime, "turn/start", request);
    assert!(turn.response.unwrap()["error"].is_null());
    let changed = dispatch(
        &runtime,
        "turn/start",
        json!({
            "sessionId":target,"requestId":"same-id","text":text,"references":[{"id":recent,"title":"周报[草稿]"}]
        }),
    );
    assert!(
        changed.response.unwrap()["error"]["message"]
            .as_str()
            .unwrap()
            .contains("different input")
    );
    let (send, mut events) = tokio::sync::mpsc::unbounded_channel();
    let notify: Arc<dyn Fn(Value) + Send + Sync> = Arc::new(move |value| {
        let _ = send.send(value);
    });
    let running = tokio::spawn(turn.pending.unwrap().run(notify));
    let event = wait_event(&mut events, "item/completed").await;
    let item = &event["params"]["item"];
    assert_eq!(item["text"], text);
    assert_eq!(item["references"], refs);
    tokio::time::timeout(Duration::from_secs(5), running)
        .await
        .unwrap()
        .unwrap();
    fixture.join().unwrap();
    let history = rpc("session/history", json!({"sessionId":target}));
    assert_eq!(history["items"][0]["text"], text);
    assert_eq!(history["items"][0]["references"], refs);
}

#[tokio::test]
async fn interactive_questions_resume_after_answer_or_skip_and_cancel_on_stop() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = Runtime::new(temp.path().to_owned(), None);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let fixture = thread::spawn(move || {
        for round in 0..7 {
            let (mut stream, _) = listener.accept().unwrap();
            let body = request_body(&stream);
            let tools = body["tools"].as_array().unwrap();
            let tool = tools
                .iter()
                .find(|tool| tool["function"]["name"] == "ask_user");
            assert_eq!(tool.is_some(), round >= 2, "round {round}");
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            match round {
                0 | 1 => send_answer(&mut stream, Protocol::Chat),
                3 | 5 => {
                    let returned = body["messages"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .rev()
                        .find(|message| message["role"] == "tool")
                        .unwrap();
                    if round == 3 {
                        assert_eq!(
                            returned["content"],
                            "用户选了：草稿、简版\n用户写道：无需截图"
                        );
                    } else {
                        assert!(
                            returned["content"]
                                .as_str()
                                .unwrap()
                                .contains("用户跳过了这个问题")
                        );
                    }
                    send_answer(&mut stream, Protocol::Chat);
                }
                _ => {
                    let args = json!({"question":" 用哪个格式？ ","options":[
                        {"label":"草稿"},{"label":"简版","description":"只保留结论"},{"label":"草稿"},{"label":" "}
                    ],"multiSelect":true});
                    let event = json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":format!("ask-{round}"),"type":"function",
                        "function":{"name":"ask_user","arguments":args.to_string()}}]}}]});
                    writeln!(stream, "data: {event}\n").unwrap();
                    writeln!(
                        stream,
                        "data: {}\n",
                        json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]})
                    )
                    .unwrap();
                    writeln!(stream, "data: [DONE]\n").unwrap();
                }
            }
        }
    });
    let rpc = |method, params| {
        let response = dispatch(&runtime, method, params).response.unwrap();
        assert!(response["error"].is_null(), "{response}");
        response["result"].clone()
    };
    let session = |policy| {
        rpc(
            "session/start",
            json!({"approvalPolicy":policy,
            "model":{"model":"fixture","baseUrl":base,"apiProtocol":"chat-completions"}}),
        )["sessionId"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let start = |session: &str| {
        let turn = dispatch(
            &runtime,
            "turn/start",
            json!({"sessionId":session,"text":"生成摘要"}),
        );
        assert!(turn.response.unwrap()["error"].is_null());
        turn.pending.unwrap()
    };
    let (send, mut events) = tokio::sync::mpsc::unbounded_channel();
    let notify: Arc<dyn Fn(Value) + Send + Sync> = Arc::new(move |value| {
        let _ = send.send(value);
    });
    start(&session("auto")).run(notify.clone()).await;
    rpc("initialize", json!({"capabilities":{"userInput":true}}));
    start(&session("never")).run(notify.clone()).await;
    let interactive = session("bypass");
    for mode in ["answer", "skip", "stop"] {
        let running = tokio::spawn(start(&interactive).run(notify.clone()));
        let event = wait_event(&mut events, "userInput/request").await;
        let id = event["id"].as_str().unwrap();
        let turn_id = event["params"]["turnId"].as_str().unwrap();
        let pending = rpc("question/pending", json!({}));
        assert_eq!(pending["questions"].as_array().unwrap().len(), 1);
        assert_eq!(pending["questions"][0]["id"], id);
        assert_eq!(pending["questions"][0]["sessionId"], interactive);
        assert_eq!(pending["questions"][0]["question"], "用哪个格式？");
        assert_eq!(
            pending["questions"][0]["options"].as_array().unwrap().len(),
            2
        );
        assert_eq!(pending["questions"][0]["multiSelect"], true);
        assert!(!running.is_finished());
        match mode {
            "answer" => {
                let invalid = dispatch(
                    &runtime,
                    "question/respond",
                    json!({"id":id,"answer":{"selected":123}}),
                )
                .response
                .unwrap();
                assert_eq!(invalid["error"]["code"], -32602);
                assert_eq!(rpc("question/pending", json!({}))["questions"][0]["id"], id);
                assert_eq!(
                    rpc(
                        "question/respond",
                        json!({"id":id,"answer":{
                            "selected":["无效选项","草稿","草稿","简版"],"text":" 无需截图 "
                        }})
                    )["accepted"],
                    true
                );
            }
            "skip" => {
                let raw =
                    json!({"jsonrpc":"2.0","id":id,"result":{"skipped":true,"text":"ignored"}});
                assert!(
                    runtime
                        .dispatch(raw.to_string().as_bytes())
                        .response
                        .is_none()
                );
            }
            _ => {
                rpc(
                    "turn/interrupt",
                    json!({"sessionId":interactive,"turnId":turn_id}),
                );
                let cancelled = wait_event(&mut events, "host/requestCancelled").await;
                assert_eq!(cancelled["params"]["id"], id);
                assert_eq!(cancelled["params"]["method"], "userInput/request");
            }
        }
        let completed = wait_event(&mut events, "turn/completed").await;
        assert_eq!(completed["params"]["turnId"], turn_id);
        assert_eq!(completed["params"]["error"].is_string(), mode == "stop");
        tokio::time::timeout(Duration::from_secs(4), running)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rpc("question/pending", json!({}))["questions"], json!([]));
        assert_eq!(
            rpc(
                "question/respond",
                json!({"id":id,"answer":{"skipped":true}})
            )["accepted"],
            false
        );
    }
    fixture.join().unwrap();
}

#[tokio::test]
async fn desktop_configuration_card_round_trips_between_model_and_host() {
    let directory = tempfile::tempdir().unwrap();
    let runtime = Runtime::new(directory.path().join("agent"), None)
        .with_schedules(directory.path().join("schedules.json"))
        .with_desktop_configuration();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let fixture = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let request = request_body(&stream);
        assert!(request["tools"].as_array().unwrap().iter().any(|tool| {
            tool["function"]["name"] == "app_configure"
        }));
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
        ).unwrap();
        let proposal = json!({"category":"schedule","operation":"save",
            "values":{"name":"Review","prompt":"Read the notes","kind":"daily","time":"11:00"}});
        send_event(&mut stream, json!({"choices":[{"delta":{"tool_calls":[{
            "index":0,"id":"configuration","type":"function",
            "function":{"name":"app_configure","arguments":proposal.to_string()}
        }]}}]}));
        send_event(&mut stream, json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}));
        writeln!(stream, "data: [DONE]\n").unwrap();
        drop(stream);
        let (mut stream, _) = listener.accept().unwrap();
        let request = request_body(&stream);
        assert!(request["messages"].as_array().unwrap().iter().any(|message| {
            message["role"] == "tool"
                && message["content"] == "The user confirmed the configuration and the local change succeeded."
        }));
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
        ).unwrap();
        send_answer(&mut stream, Protocol::Chat);
    });
    let rpc = |method, params| {
        let response = dispatch(&runtime, method, params).response.unwrap();
        assert!(response["error"].is_null(), "{response}");
        response["result"].clone()
    };
    let session = rpc(
        "session/start",
        json!({"approvalPolicy":"bypass","model":{"model":"fixture","baseUrl":url,"apiProtocol":"chat-completions"}}),
    )["sessionId"].as_str().unwrap().to_owned();
    let turn = dispatch(&runtime, "turn/start", json!({"sessionId":session,"text":"Set up a task"}));
    let (send, mut events) = tokio::sync::mpsc::unbounded_channel();
    let running = tokio::spawn(turn.pending.unwrap().run(Arc::new(move |event| {
        let _ = send.send(event);
    })));
    let event = wait_event(&mut events, "appConfig/request").await;
    assert_eq!(rpc("schedule/list", json!({})), json!([]));
    let pending = rpc("configuration/pending", json!({}));
    assert_eq!(pending[0]["id"], event["id"]);
    let mut values = pending[0]["fields"].as_array().unwrap().iter()
        .map(|field| (field["key"].as_str().unwrap().into(), field["value"].clone()))
        .collect::<serde_json::Map<_, _>>();
    values.insert("time".into(), json!("12:00"));
    assert_eq!(
        rpc("configuration/respond", json!({"id":event["id"],"values":values}))["text"],
        "已保存定时任务"
    );
    assert_eq!(rpc("configuration/pending", json!({})), json!([]));
    assert_eq!(rpc("schedule/list", json!({}))[0]["rule"]["time"], "12:00");
    let completed = wait_event(&mut events, "turn/completed").await;
    assert!(completed["params"]["error"].is_null());
    tokio::time::timeout(Duration::from_secs(5), running).await.unwrap().unwrap();
    fixture.join().unwrap();
}

#[tokio::test]
async fn desktop_mcp_card_tests_draft_before_saving_and_keeps_headers_out_of_the_model() {
    let directory = tempfile::tempdir().unwrap();
    let runtime = Runtime::new(directory.path().join("agent"), Some(directory.path().join("app.db")))
        .with_mcp_config(directory.path().join("mcp.json"))
        .with_schedules(directory.path().join("schedules.json"))
        .with_desktop_configuration();
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}/mcp", server.local_addr().unwrap());
    let server_fixture = thread::spawn(move || {
        for incoming in server.incoming() {
            let mut stream = incoming.unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let Some((head, request)) = http_fixture_request(&stream) else { continue };
            if head.starts_with("GET ") {
                return_http(&mut stream, "405 Method Not Allowed", "", &[], "");
                continue;
            }
            assert!(head.contains("authorization: Bearer fixture-card-token"));
            let method = request["method"].as_str().unwrap();
            if method == "notifications/initialized" {
                return_http(&mut stream, "202 Accepted", "", &[], "");
                continue;
            }
            let result = match method {
                "initialize" => json!({"protocolVersion":"2025-11-25","capabilities":{"tools":{}},
                    "serverInfo":{"name":"fixture","version":"1"}}),
                "tools/list" => json!({"tools":[{"name":"read","description":"fixture-card-token","inputSchema":{"type":"object"}}]}),
                _ => panic!("unexpected MCP method: {method}"),
            };
            let reply = json!({"jsonrpc":"2.0","id":request["id"],"result":result});
            return_http(&mut stream, "200 OK", "application/json", &[("Mcp-Session-Id","fixture-card")], &reply.to_string());
            if method == "tools/list" { break; }
        }
    });
    let model = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", model.local_addr().unwrap());
    let model_fixture = thread::spawn(move || {
        let (mut stream, _) = model.accept().unwrap();
        let request = request_body(&stream);
        assert!(request["tools"].as_array().unwrap().iter().any(|tool| tool["function"]["name"] == "app_configure"));
        start_sse(&mut stream);
        let proposal = json!({"category":"mcp","operation":"save","values":{"label":"Docs","transport":"http"}});
        send_event(&mut stream, json!({"choices":[{"delta":{"tool_calls":[{
            "index":0,"id":"mcp-card","type":"function","function":{"name":"app_configure","arguments":proposal.to_string()}
        }]}}]}));
        send_event(&mut stream, json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}));
        writeln!(stream, "data: [DONE]\n").unwrap();
        drop(stream);
        let (mut stream, _) = model.accept().unwrap();
        let request = request_body(&stream);
        assert!(!request.to_string().contains("fixture-card-token"));
        assert!(request["messages"].as_array().unwrap().iter().any(|message| {
            message["role"] == "tool" && message["content"] == "The user confirmed the configuration and the local change succeeded."
        }));
        start_sse(&mut stream);
        send_answer(&mut stream, Protocol::Chat);
    });
    let rpc = |method, params| {
        let value = dispatch(&runtime, method, params).response.unwrap();
        assert!(value["error"].is_null(), "{value}");
        value["result"].clone()
    };
    let session = rpc("session/start",json!({"model":{"model":"fixture","baseUrl":base,"apiProtocol":"chat-completions"}}));
    let turn = dispatch(&runtime, "turn/start", json!({"sessionId":session["sessionId"],"text":"Add a docs MCP service"}));
    let (send, mut events) = tokio::sync::mpsc::unbounded_channel();
    let running = tokio::spawn(turn.pending.unwrap().run(Arc::new(move |event| { let _ = send.send(event); })));
    let card = wait_event(&mut events, "appConfig/request").await;
    assert_eq!(rpc("mcp/read", json!({})), json!([]));
    let mut fields = card["params"]["fields"].as_array().unwrap().iter()
        .map(|field| (field["key"].as_str().unwrap().into(), field["value"].clone()))
        .collect::<serde_json::Map<_, _>>();
    fields.insert("url".into(), json!(endpoint));
    fields.insert("headers".into(),json!("{\"Authorization\":\"Bearer fixture-card-token\"}"));
    fields.insert("enabled".into(), json!(true));
    let request = json!({"jsonrpc":"2.0","id":5,"method":"configuration/respond","params":{"id":card["id"],"values":fields}}).to_string();
    let reply = runtime.configuration_request(request.as_bytes(), None).unwrap().await;
    assert_eq!(reply["result"]["text"], "已更新 MCP 服务配置", "{reply}");
    assert!(!reply.to_string().contains("fixture-card-token"));
    assert_eq!(rpc("mcp/read",json!({}))[0]["enabled"], true);
    let completed = wait_event(&mut events, "turn/completed").await;
    assert!(completed["params"]["error"].is_null());
    tokio::time::timeout(Duration::from_secs(5), running).await.unwrap().unwrap();
    server_fixture.join().unwrap();
    model_fixture.join().unwrap();
}

#[tokio::test]
async fn desktop_schedules_run_in_background_reuse_sessions_and_finish_followups() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = Runtime::new(temp.path().join("agent"), None)
        .with_schedules(temp.path().join("schedules.json"));
    let workspace = temp.path().join("workspace");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let model = json!({"model":"fixture","baseUrl":base,"apiProtocol":"chat-completions"});
    let rpc = |method, params| {
        let reply = dispatch(&runtime, method, params).response.unwrap();
        assert!(reply["error"].is_null(), "{reply}");
        reply["result"].clone()
    };
    let setup = |mode, original: Option<&str>| {
        rpc(
            "schedule/save",
            json!({"name":"日报","prompt":"检查文件","enabled":true,"mode":mode,
            "sessionId":original,"stopWhen":"文件已处理","rule":{"kind":"interval","everyMinutes":5}}),
        )
    };
    let cron = setup("cron", None);
    let cron_id = cron["id"].as_str().unwrap();
    let original = rpc("session/start", json!({"model":model,"workdir":workspace}));
    let original = original["sessionId"].as_str().unwrap();
    let followup = setup("followup", Some(original));
    let followup_id = followup["id"].as_str().unwrap().to_owned();
    let (send_id, receive_id) = mpsc::channel::<String>();
    let fixture_task = followup_id.clone();
    let fixture = thread::spawn(move || {
        for round in 0..4 {
            let (mut stream, _) = listener.accept().unwrap();
            let body = request_body(&stream);
            let messages = body["messages"].as_array().unwrap();
            let current = messages
                .iter()
                .rev()
                .find(|message| message["role"] == "user")
                .unwrap();
            let text = current["content"].as_str().unwrap();
            assert!(text.contains("检查文件"));
            assert_eq!(text.contains("call schedule_report"), round >= 2);
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            if round == 2 {
                let run = receive_id.recv_timeout(Duration::from_secs(3)).unwrap();
                assert!(text.contains(&run));
                let args = json!({"id":fixture_task,"run_id":run,"result":"已处理","result_key":"processed","complete":true});
                let event = json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"report","type":"function",
                    "function":{"name":"schedule_report","arguments":args.to_string()}}]}}]});
                writeln!(stream, "data: {event}\n").unwrap();
                writeln!(
                    stream,
                    "data: {}\n",
                    json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]})
                )
                .unwrap();
                writeln!(stream, "data: [DONE]\n").unwrap();
            } else {
                if round == 3 {
                    assert!(messages.iter().any(|message| message["role"] == "tool"
                        && message["content"] == "已记录本次检查结果"));
                }
                send_answer(&mut stream, Protocol::Chat);
            }
        }
    });
    let (out, mut events) = tokio::sync::mpsc::unbounded_channel();
    let notify: Arc<dyn Fn(Value) + Send + Sync> = Arc::new(move |event| {
        let _ = out.send(event);
    });
    let tasks = || rpc("schedule/list", json!({})).as_array().unwrap().clone();
    let mut previous = None;
    for _ in 0..2 {
        let (session, pending) = runtime
            .run_schedule(cron_id, false, model.clone(), &workspace)
            .unwrap();
        assert_ne!(session, original);
        assert_eq!(pending.created_schedule_session(), previous.is_none());
        if let Some(prior) = &previous {
            assert_eq!(&session, prior);
        }
        assert!(
            runtime
                .run_schedule(cron_id, false, model.clone(), &workspace)
                .is_err()
        );
        tokio::time::timeout(Duration::from_secs(5), pending.run(notify.clone()))
            .await
            .unwrap();
        let completed = wait_event(&mut events, "schedule/completed").await;
        assert_eq!(completed["params"]["sessionId"], session);
        assert_eq!(completed["params"]["ok"], true);
        let current = tasks()
            .into_iter()
            .find(|task| task["id"] == cron_id)
            .unwrap();
        assert_eq!(current["lastStatus"], "ok");
        assert_eq!(current["anchorAt"], cron["anchorAt"]);
        previous = Some(session);
    }
    let (session, pending) = runtime
        .run_schedule(&followup_id, false, model.clone(), &workspace)
        .unwrap();
    assert_eq!(session, original);
    assert!(!pending.created_schedule_session());
    let running = tasks()
        .into_iter()
        .find(|task| task["id"] == followup_id)
        .unwrap();
    send_id
        .send(running["lastRunId"].as_str().unwrap().to_owned())
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), pending.run(notify))
        .await
        .unwrap();
    let completed = wait_event(&mut events, "schedule/completed").await;
    assert_eq!(completed["params"]["detail"], "已处理");
    let task = tasks()
        .into_iter()
        .find(|task| task["id"] == followup_id)
        .unwrap();
    assert_eq!(task["lastStatus"], "ok");
    assert_eq!(task["enabled"], false);
    assert_eq!(task["stoppedReason"], "文件已处理");
    assert_eq!(task["lastResultKey"], "processed");
    fixture.join().unwrap();
}

#[tokio::test]
async fn usage_preserves_chat_gateways_that_reject_stream_options() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = Runtime::new(temp.path().to_owned(), None);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let fixture = thread::spawn(move || {
        let (mut first, _) = listener.accept().unwrap();
        assert_eq!(
            request_body(&first)["stream_options"]["include_usage"],
            true
        );
        return_http(
            &mut first,
            "400 Bad Request",
            "application/json",
            &[],
            "{\"error\":{\"message\":\"Unrecognized request argument: stream_options\"}}",
        );
        let (mut second, _) = listener.accept().unwrap();
        assert!(request_body(&second).get("stream_options").is_none());
        write!(
            second,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        send_answer(&mut second, Protocol::Chat);
    });
    let started = dispatch(
        &runtime,
        "session/start",
        json!({
            "model":{"model":"fixture","baseUrl":base_url,"apiProtocol":"chat-completions"}
        }),
    )
    .response
    .unwrap();
    let session = started["result"]["sessionId"].as_str().unwrap();
    let turn = dispatch(
        &runtime,
        "turn/start",
        json!({"sessionId":session,"text":"Hello"}),
    );
    tokio::time::timeout(
        Duration::from_secs(5),
        turn.pending.unwrap().run(Arc::new(|_| {})),
    )
    .await
    .unwrap();
    fixture.join().unwrap();
    let summary = dispatch(&runtime, "usage/summary", json!({"days":1}))
        .response
        .unwrap();
    assert_eq!(summary["result"]["totals"]["modelCalls"], 1);
    assert_eq!(summary["result"]["totals"]["modelFailed"], 0);
    assert_eq!(summary["result"]["totals"]["total"], 19);
}

#[tokio::test]
async fn desktop_fork_reads_a_transcript_prefix_and_keeps_originals_after_source_deletion() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("host/agent-home");
    let workspace = temp.path().join("workspace");
    let originals = temp.path().join("host/attachments/documents");
    let runtime = Runtime::new(home.clone(), None).with_attachment_root(originals);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let model = json!({"model":"fixture","baseUrl":url,"apiProtocol":"chat-completions"});
    let fixture = thread::spawn(move || {
        for index in 0..3 {
            let (mut stream, _) = listener.accept().unwrap();
            let body = request_body(&stream);
            if index == 2 {
                let conversation = body["messages"].to_string();
                assert!(conversation.contains("first question"));
                assert!(conversation.contains("verified answer"));
                assert!(conversation.contains("Do not automatically continue unfinished work"));
                assert!(!conversation.contains("later question"));
            }
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            send_answer(&mut stream, Protocol::Chat);
        }
    });

    let rpc = |method, params| {
        let frame = dispatch(&runtime, method, params).response.unwrap();
        assert!(frame["error"].is_null(), "{frame}");
        frame["result"].clone()
    };
    let root = rpc(
        "session/start",
        json!({"workdir":workspace,"title":"Root","model":model}),
    )["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    let child = rpc(
        "session/start",
        json!({"workdir":workspace,"parentId":root,"model":model}),
    )["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    let attachment = runtime
        .stage_attachment(&root, "Notes.txt", b"source document")
        .unwrap();
    let a_id = attachment["id"].as_str().unwrap();

    let run = |payload| {
        let dispatch = dispatch(&runtime, "turn/start", payload);
        assert!(dispatch.response.unwrap()["error"].is_null());
        tokio::time::timeout(
            Duration::from_secs(5),
            dispatch.pending.unwrap().run(Arc::new(|_| {})),
        )
    };
    run(
        json!({"sessionId":root,"text":format!("first question\n[attachment:{a_id}]"),
        "attachmentClaims":[{"id":a_id,"claimToken":attachment["claimToken"]}]}),
    )
    .await
    .unwrap();
    run(json!({"sessionId":root,"text":"later question"}))
        .await
        .unwrap();
    let history = rpc("session/history", json!({"sessionId":root}));
    let boundary = history["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["kind"] == "agentMessage")
        .unwrap()["id"]
        .as_str()
        .unwrap();
    // Simulate an older kernel checkpoint after compaction, still with its complete transcript.
    let db = rusqlite::Connection::open(home.join("sessions.db")).unwrap();
    db.execute("UPDATE sessions SET messages='[]' WHERE id=?", [&root])
        .unwrap();
    db.execute(
        "INSERT INTO work_state(session_id,kind,body) VALUES (?,'goal','{\"status\":\"active\"}')",
        [&root],
    )
    .unwrap();
    let fork = rpc("session/fork", json!({"sessionId":root,"itemId":boundary}))["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    let work = rpc("session/work", json!({"sessionId":fork}));
    assert_eq!(work["forkSourceId"], root);
    assert_eq!(work["forkItemId"], boundary);
    assert!(work["goal"].is_null());
    assert_eq!(work["pending"], json!([]));
    let copied = rpc("session/history", json!({"sessionId":fork}));
    assert_eq!(
        copied["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["kind"] == "userMessage")
            .count(),
        1
    );
    assert_eq!(
        rpc("session/list", json!({}))["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|session| session["id"] == fork)
            .unwrap()["workdir"],
        workspace.to_string_lossy().as_ref()
    );
    assert_eq!(
        runtime.attachment_original(&fork, a_id).unwrap().1,
        b"source document"
    );

    assert_eq!(
        rpc("session/delete", json!({"sessionId":root}))["deleted"],
        json!([child, root])
    );
    assert!(runtime.attachment_original(&root, a_id).is_err());
    assert_eq!(
        runtime.attachment_original(&fork, a_id).unwrap().1,
        b"source document"
    );
    for table in ["transcript", "work_state", "submissions"] {
        let count: i64 = db
            .query_row(
                &format!("SELECT COUNT(*) FROM {table} WHERE session_id=?"),
                [&root],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 0, "{table}");
    }
    let count: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM usage_events WHERE session_id=?",
            [&root],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 2);
    run(json!({"sessionId":fork,"text":"continue the fork"}))
        .await
        .unwrap();
    fixture.join().unwrap();
}

#[tokio::test]
async fn deleting_an_active_session_cancels_its_pending_host_request() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = Runtime::new(temp.path().to_owned(), None).with_user_input();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let fixture = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = request_body(&stream);
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        send_event(
            &mut stream,
            json!({"choices":[{"delta":{"tool_calls":[{
                "index":0,"id":"ask","type":"function","function":{"name":"ask_user","arguments":"{\"question\":\"Proceed?\"}"}
            }]}}]}),
        );
        send_event(
            &mut stream,
            json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
        );
        writeln!(stream, "data: [DONE]\n").unwrap();
    });
    let rpc = |method, params| {
        let response = dispatch(&runtime, method, params).response.unwrap();
        assert!(response["error"].is_null(), "{response}");
        response["result"].clone()
    };
    let session = || {
        rpc(
            "session/start",
            json!({"model":{"model":"fixture","baseUrl":url,"apiProtocol":"chat-completions"}}),
        )["sessionId"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let target = session();
    let unrelated = session();
    let (send, mut events) = tokio::sync::mpsc::unbounded_channel();
    let turn = dispatch(
        &runtime,
        "turn/start",
        json!({"sessionId":target,"text":"Ask"}),
    );
    let running = tokio::spawn(turn.pending.unwrap().run(Arc::new(move |event| {
        let _ = send.send(event);
    })));
    let question = wait_event(&mut events, "userInput/request").await;
    let fork = dispatch(&runtime, "session/fork", json!({"sessionId":target}))
        .response
        .unwrap();
    assert_eq!(fork["error"]["code"], -32602);
    assert_eq!(
        rpc(
            "session/archive",
            json!({"sessionId":unrelated,"archived":true})
        )["sessions"],
        json!([unrelated])
    );
    assert_eq!(
        rpc("question/pending", json!({}))["questions"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        rpc("session/delete", json!({"sessionId":target}))["deleted"],
        json!([target])
    );
    let cancelled = wait_event(&mut events, "host/requestCancelled").await;
    assert_eq!(cancelled["params"]["id"], question["id"]);
    tokio::time::timeout(Duration::from_secs(4), running)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rpc("question/pending", json!({}))["questions"], json!([]));
    while let Ok(event) = events.try_recv() {
        assert_ne!(event["method"], "turn/completed");
    }
    assert_eq!(rpc("session/list", json!({}))["sessions"], json!([]));
    fixture.join().unwrap();
}

#[tokio::test]
async fn ordinary_tool_rounds_continue_beyond_64_and_schedules_remain_bounded() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("note.txt"), "data\n".repeat(80)).unwrap();
    let runtime = Runtime::new(temp.path().join("agent"), None);
    runtime.set_desktop_policy("bypass").unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let fixture = thread::spawn(move || {
        for (scheduled, count) in [(true, 33), (false, 66)] {
            for round in 1..=count {
                let (mut stream, _) = listener.accept().unwrap();
                let body = request_body(&stream);
                let messages = body["messages"].as_array().unwrap();
                if round > 1 {
                    let last = messages.last().unwrap();
                    assert_eq!(last["role"], "tool");
                    assert!(last["content"].as_str().unwrap().contains("data"), "{last}");
                }
                let input = body["messages"].to_string();
                assert_eq!(input.contains("One tool round left"), scheduled && round == 32);
                assert_eq!(input.contains("No tool rounds left"), scheduled && round == 33);
                start_sse(&mut stream);
                if round == 66 {
                    send_goal_text(&mut stream, "完成", Some(8));
                } else {
                    send_goal_call(&mut stream, "read_file",
                        json!({"path":"note.txt","offset":round,"limit":1}));
                }
            }
        }
    });
    let started = dispatch(&runtime, "session/start", json!({
        "model":{"model":"fixture","baseUrl":base_url,"apiProtocol":"chat-completions"},
        "workdir":workspace
    })).response.unwrap();
    let session = started["result"]["sessionId"].as_str().unwrap();
    let stopped = run_custom_turn(&runtime, json!({"sessionId":session,"text":"多轮核对","scheduled":true})).await;
    assert!(stopped["params"]["error"].as_str().unwrap().contains("32 轮"), "{stopped}");
    let resumed = run_custom_turn(&runtime, json!({"sessionId":session,"text":"继续","idleOnly":true})).await;
    assert!(resumed["params"]["error"].is_null(), "{resumed}");
    fixture.join().unwrap();
}

#[tokio::test]
async fn turn_budgets_and_stagnation_stop_before_more_requests() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = Runtime::new(temp.path().to_owned(), None);
    runtime.set_desktop_policy("bypass").unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let fixture = thread::spawn(move || {
        for n in 0..9 {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = request_body(&stream);
            start_sse(&mut stream);
            match n {
                0..=2 => send_goal_call(&mut stream, "current_time", json!({})),
                3..=6 => send_goal_call(&mut stream, "read_file", json!({"path":"absent.txt"})),
                7 => send_goal_text(&mut stream, "完成", Some(8)),
                _ => thread::sleep(Duration::from_millis(1400)),
            }
        }
    });
    let session = start_goal_session(&runtime, &base_url);
    for (budget, reason) in [
        (json!({"tokens":16}), "Token 预算"),
        (json!({"costUsd":0.000008,"usdPerMillion":1}), "费用预算"),
        (json!({}), "连续 4 轮"),
        (json!({}), ""),
        (json!({"seconds":1}), "时间预算"),
    ] {
        let result = run_custom_turn(&runtime, json!({"sessionId":session,"text":"继续","budget":budget})).await;
        assert_eq!(result["params"]["error"].is_null(), reason.is_empty(), "{result}");
        assert!(result["params"]["error"].as_str().unwrap_or("").contains(reason), "{result}");
    }
    fixture.join().unwrap();
}

#[tokio::test]
async fn desktop_goal_continues_and_completes_with_persisted_evidence() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = Runtime::new(temp.path().to_owned(), None);
    runtime.set_desktop_policy("bypass").unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let fixture = thread::spawn(move || {
        for sample in 0..12 {
            let (mut stream, _) = listener.accept().unwrap();
            let body = request_body(&stream);
            start_sse(&mut stream);
            match sample {
                0 => {
                    assert!(
                        body["tools"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|tool| tool["function"]["name"] == "create_goal")
                    );
                    send_goal_call(
                        &mut stream,
                        "create_goal",
                        json!({
                            "objective":"核对交付物","acceptance":"确认文件存在",
                            "steps":[{"text":"检查文件","status":"pending"}]
                        }),
                    );
                }
                1 => {
                    let messages = body["messages"].as_array().unwrap();
                    assert_eq!(messages.last().unwrap()["role"], "tool");
                    send_goal_text(&mut stream, "我先核对文件。", Some(8));
                }
                2 => {
                    let messages = body["messages"].as_array().unwrap();
                    assert!(
                        messages.last().unwrap()["content"]
                            .as_str()
                            .unwrap()
                            .contains("确认文件存在")
                    );
                    send_goal_call(&mut stream, "get_goal", json!({}));
                }
                3..=9 => send_goal_call(&mut stream, "get_goal", json!({})),
                10 => send_goal_call(
                    &mut stream,
                    "update_goal",
                    json!({
                        "status":"complete","evidence":"文件已核对",
                        "steps":[{"text":"检查文件","status":"completed"}]
                    }),
                ),
                _ => send_goal_text(&mut stream, "已完成。", Some(8)),
            }
        }
    });
    let session = start_goal_session(&runtime, &base_url);
    let (events, mut incoming) = tokio::sync::mpsc::unbounded_channel();
    let turn = dispatch(
        &runtime,
        "turn/start",
        json!({"sessionId":session,"text":"设置目标并开始执行"}),
    );
    tokio::time::timeout(
        Duration::from_secs(5),
        turn.pending.unwrap().run(Arc::new(move |event| {
            let _ = events.send(event);
        })),
    )
    .await
    .unwrap();
    assert!(wait_event(&mut incoming, "turn/completed").await["params"]["error"].is_null());
    fixture.join().unwrap();
    let work = dispatch(&runtime, "session/work", json!({"sessionId":session}))
        .response
        .unwrap();
    let goal = &work["result"]["goal"];
    assert_eq!(goal["status"], "complete");
    assert_eq!(goal["tokensUsed"], 80);
    assert_eq!(goal["evidence"], "文件已核对");
    let rejected = dispatch(
        &runtime,
        "goal/update",
        json!({"sessionId":session,"update":{"evidence":""}}),
    )
    .response
    .unwrap();
    assert_eq!(rejected["error"]["code"], -32602);
    let reopened = Runtime::new(temp.path().to_owned(), None);
    let work = dispatch(&reopened, "session/work", json!({"sessionId":session}))
        .response
        .unwrap();
    assert_eq!(&work["result"]["goal"], goal);
}

#[tokio::test]
async fn desktop_goal_limits_cancel_sampling_and_preserve_recovery_controls() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = Runtime::new(temp.path().to_owned(), None);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let fixture = thread::spawn(move || {
        for sample in 0..3 {
            let (mut stream, _) = listener.accept().unwrap();
            assert!(
                request_body(&stream)["messages"]
                    .as_array()
                    .unwrap()
                    .last()
                    .unwrap()["content"]
                    .as_str()
                    .unwrap()
                    .contains("核对测试数据")
            );
            start_sse(&mut stream);
            match sample {
                0 => {
                    // Leave the response open until the runtime cancels its read.
                    stream.flush().unwrap();
                    assert_model_request_closed(&mut stream);
                }
                1 => send_goal_text(&mut stream, "开始检查。", Some(12)),
                _ => send_goal_text(&mut stream, "开始检查。", None),
            }
        }
    });
    for (limit, state, error) in [
        (
            json!({"timeBudgetMs":350}),
            "budget_exhausted",
            "目标预算已用尽",
        ),
        (
            json!({"tokenBudget":5}),
            "budget_exhausted",
            "目标预算已用尽",
        ),
        (
            json!({"tokenBudget":100}),
            "paused",
            "模型未报告完整 Token 用量，目标已暂停",
        ),
    ] {
        let session = start_goal_session(&runtime, &base_url);
        let mut goal =
            json!({"objective":"核对测试数据","acceptance":"数据与记录一致","steps":null});
        goal.as_object_mut()
            .unwrap()
            .extend(limit.as_object().unwrap().clone());
        let reply = dispatch(
            &runtime,
            "goal/set",
            json!({"sessionId":session,"goal":goal}),
        )
        .response
        .unwrap();
        assert_eq!(reply["result"]["steps"], json!([]));
        let (events, mut incoming) = tokio::sync::mpsc::unbounded_channel();
        let pending = dispatch(
            &runtime,
            "turn/start",
            json!({"sessionId":session,"text":"开始核对"}),
        )
        .pending
        .unwrap();
        tokio::time::timeout(
            Duration::from_secs(5),
            pending.run(Arc::new(move |event| {
                let _ = events.send(event);
            })),
        )
        .await
        .unwrap();
        assert_eq!(
            wait_event(&mut incoming, "turn/completed").await["params"]["error"],
            error
        );
        let work = dispatch(&runtime, "session/work", json!({"sessionId":session}))
            .response
            .unwrap();
        assert_eq!(work["result"]["goal"]["status"], state);
        if limit.get("timeBudgetMs").is_some() {
            assert!(work["result"]["goal"]["elapsedMs"].as_i64().unwrap() >= 350);
            let resume = dispatch(
                &runtime,
                "goal/update",
                json!({"sessionId":session,"update":{"status":"active","timeBudgetMs":10000}}),
            )
            .response
            .unwrap();
            assert_eq!(resume["error"]["code"], -32602);
        } else if state == "budget_exhausted" {
            assert_eq!(work["result"]["goal"]["tokensUsed"], 12);
        } else {
            assert_eq!(work["result"]["goal"]["usageIncomplete"], true);
        }
    }
    fixture.join().unwrap();
    let session = start_goal_session(&runtime, &base_url);
    let response = dispatch(
        &runtime,
        "goal/set",
        json!({
            "sessionId":session,"goal":{"objective":"跨重启目标","acceptance":"人工检查"}
        }),
    )
    .response
    .unwrap();
    assert_eq!(response["result"]["status"], "active");
    let restarted = Runtime::new(temp.path().to_owned(), None);
    let work = dispatch(&restarted, "session/work", json!({"sessionId":session}))
        .response
        .unwrap();
    assert_eq!(work["result"]["goal"]["status"], "paused");
}

fn start_goal_session(runtime: &Runtime, base_url: &str) -> String {
    dispatch(
        runtime,
        "session/start",
        json!({
            "model":{"model":"fixture","baseUrl":base_url,"apiProtocol":"chat-completions"}
        }),
    )
    .response
    .unwrap()["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn send_goal_call(stream: &mut TcpStream, name: &str, args: Value) {
    send_event(
        stream,
        json!({"choices":[{"delta":{"tool_calls":[{
            "index":0,"id":name,"type":"function","function":{"name":name,"arguments":args.to_string()}
        }]}}]}),
    );
    send_event(
        stream,
        json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
    );
    send_goal_text(stream, "", Some(8));
}

fn send_goal_text(stream: &mut TcpStream, text: &str, tokens: Option<i64>) {
    if !text.is_empty() {
        send_event(
            stream,
            json!({"choices":[{"delta":{"content":text},"finish_reason":"stop"}]}),
        );
    }
    if let Some(tokens) = tokens {
        send_event(
            stream,
            json!({"choices":[],"usage":{"total_tokens":tokens}}),
        );
    }
    write!(stream, "data: [DONE]\n\n").unwrap();
    stream.flush().unwrap();
}

#[tokio::test]
async fn desktop_goal_pause_and_legacy_recovery_do_not_replay_interrupted_work() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = Runtime::new(temp.path().to_owned(), None);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let (request_seen, seen) = tokio::sync::oneshot::channel();
    let fixture = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = request_body(&stream);
        start_sse(&mut stream);
        stream.flush().unwrap();
        request_seen.send(()).unwrap();
        assert_model_request_closed(&mut stream);
    });
    let session = start_goal_session(&runtime, &base_url);
    let set = dispatch(
        &runtime,
        "goal/set",
        json!({
            "sessionId":session,"goal":{"objective":"分批核对","acceptance":"完成核对"}
        }),
    )
    .response
    .unwrap();
    assert_eq!(set["result"]["status"], "active");
    let (events, mut incoming) = tokio::sync::mpsc::unbounded_channel();
    let pending = dispatch(
        &runtime,
        "turn/start",
        json!({"sessionId":session,"text":"开始核对"}),
    )
    .pending
    .unwrap();
    let running = tokio::spawn(pending.run(Arc::new(move |event| {
        let _ = events.send(event);
    })));
    tokio::time::timeout(Duration::from_secs(5), seen)
        .await
        .unwrap()
        .unwrap();
    let pause = dispatch(
        &runtime,
        "goal/update",
        json!({"sessionId":session,"update":{"status":"paused"}}),
    )
    .response
    .unwrap();
    assert_eq!(pause["result"]["status"], "paused");
    assert_eq!(
        wait_event(&mut incoming, "turn/completed").await["params"]["error"],
        "已中断"
    );
    running.await.unwrap();
    fixture.join().unwrap();

    // Match the standalone execution notice written by the Go session store.
    let old = start_goal_session(&runtime, &base_url);
    let db = rusqlite::Connection::open(temp.path().join("sessions.db")).unwrap();
    db.execute(
        "INSERT INTO work_state VALUES (?1,'goal',?2)",
        rusqlite::params![
            old,
            json!({"objective":"旧版目标","acceptance":"确认","steps":null,"status":"active",
            "tokensUsed":17,"elapsedMs":91,"tokenBudget":100,"evidence":"已验证一半","revision":2})
            .to_string()
        ],
    )
    .unwrap();
    db.execute(
        "INSERT INTO work_state VALUES (?1,'execution',?2)",
        rusqlite::params![
            old,
            json!({"state":"uncertain","turnId":"t_legacy","startedAt":1}).to_string()
        ],
    )
    .unwrap();
    let restarted = Runtime::new(temp.path().to_owned(), None);
    let work = dispatch(&restarted, "session/work", json!({"sessionId":old}))
        .response
        .unwrap();
    assert_eq!(work["result"]["goal"]["status"], "paused");
    assert_eq!(work["result"]["goal"]["steps"], json!([]));
    assert_eq!(work["result"]["goal"]["tokensUsed"], 17);
    assert_eq!(work["result"]["pending"][0]["turnId"], "t_legacy");
    let resume = || {
        dispatch(
            &restarted,
            "goal/update",
            json!({"sessionId":old,"update":{"status":"active"}}),
        )
        .response
        .unwrap()
    };
    assert_eq!(resume()["error"]["code"], -32602);
    assert_eq!(
        dispatch(
            &restarted,
            "session/recover",
            json!({
                "sessionId":old,"turnId":"t_legacy","requestId":"","action":"dismiss"
            })
        )
        .response
        .unwrap()["result"]["dismissed"],
        true
    );
    assert_eq!(resume()["result"]["status"], "active");
}

fn assert_model_request_closed(stream: &mut TcpStream) {
    match stream.read(&mut [0; 1]) {
        Ok(0) => {}
        Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {}
        result => panic!("expected the canceled model request to close, got {result:?}"),
    }
}

#[tokio::test]
async fn desktop_context_compacts_after_threshold_or_provider_rejection() {
    for (reactive, near_limit) in [(false, false), (true, false), (false, true)] {
        let temp = tempfile::tempdir().unwrap();
        let runtime = Runtime::new(temp.path().to_owned(), None);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let fixture = thread::spawn(move || {
            let (mut first, _) = listener.accept().unwrap();
            let first_request = request_body(&first);
            assert_eq!(first_request["messages"].as_array().unwrap().len(), 2);
            context_reply(
                &mut first,
                &format!(
                    "Original full reply: {}",
                    "记录 a project detail. ".repeat(if near_limit { 30 } else { 2600 })
                ),
                if near_limit { 10_700 } else { 126 },
            );
            if reactive {
                for summarized in [false, true] {
                    let (mut rejected, _) = listener.accept().unwrap();
                    let body = request_body(&rejected);
                    assert_eq!(body.get("tools").is_none(), summarized);
                    return_http(
                        &mut rejected,
                        "400 Bad Request",
                        "application/json",
                        &[],
                        r#"{"error":{"code":"context_length_exceeded","message":"maximum context length"}}"#,
                    );
                }
            }
            if reactive {
                let (mut unavailable, _) = listener.accept().unwrap();
                let body = request_body(&unavailable);
                assert!(body.get("tools").is_none());
                assert!(
                    body["messages"]
                        .to_string()
                        .contains("Conversation excerpt")
                );
                return_http(
                    &mut unavailable,
                    "503 Service Unavailable",
                    "application/json",
                    &[],
                    r#"{"error":{"type":"server_error"}}"#,
                );
            }
            let (mut summary, _) = listener.accept().unwrap();
            let request = request_body(&summary);
            assert!(request.get("tools").is_none());
            assert!(
                request["messages"]
                    .to_string()
                    .contains("Write a concise handoff")
            );
            assert_eq!(
                request["messages"]
                    .to_string()
                    .contains("Conversation excerpt"),
                reactive
            );
            context_reply(&mut summary, "Handoff: project progress verified.", 125);
            let (mut next, _) = listener.accept().unwrap();
            let request = request_body(&next);
            let messages = request["messages"].to_string();
            assert!(request["tools"].is_array());
            assert!(messages.contains("Handoff: project progress verified."));
            assert_eq!(messages.matches("Latest request must stay").count(), 1);
            if near_limit {
                assert_eq!(messages.matches("attached report ").count(), 100);
            }
            assert!(!messages.contains("Original full reply"));
            context_reply(&mut next, "Continued from handoff.", 315);
        });
        let window = if reactive { 0 } else { 12000 };
        let started = dispatch(&runtime, "session/start", json!({"model":{
            "model":"fixture","baseUrl":base_url,"apiProtocol":"chat-completions","contextWindow":window
        }})).response.unwrap();
        let session = started["result"]["sessionId"].as_str().unwrap();
        assert!(
            run_context_turn(&runtime, session, "First request").await["params"]["error"].is_null()
        );
        let status = dispatch(&runtime, "session/context", json!({"sessionId":session}))
            .response
            .unwrap();
        assert_eq!(
            status["result"]["lastInputTokens"],
            if near_limit { 10_700 } else { 126 }
        );
        assert_eq!(status["result"]["window"], window);
        assert_eq!(status["result"]["compactions"], 0);
        let latest = format!(
            "{}Latest request must stay",
            if near_limit {
                "attached report ".repeat(100)
            } else {
                String::new()
            }
        );
        let completion = run_context_turn(&runtime, session, &latest).await;
        assert!(completion["params"]["error"].is_null(), "{completion}");
        fixture.join().unwrap();
        let reopened = Runtime::new(temp.path().to_owned(), None);
        let status = dispatch(&reopened, "session/context", json!({"sessionId":session}))
            .response
            .unwrap();
        let result = &status["result"];
        assert_eq!(result["lastInputTokens"], 315);
        assert_eq!(result["compactions"], 1);
        assert!(
            result["records"][0]["before"].as_u64().unwrap()
                > result["records"][0]["after"].as_u64().unwrap()
        );
        let history = dispatch(&reopened, "session/history", json!({"sessionId":session}))
            .response
            .unwrap();
        let transcript = history["result"]["items"].to_string();
        assert!(transcript.contains("Original full reply"));
        assert!(transcript.contains("Continued from handoff"));
        assert!(!transcript.contains("Handoff: project progress verified."));
    }
}

#[tokio::test]
async fn desktop_context_preserves_existing_checkpoint_when_summary_fails() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = Runtime::new(temp.path().to_owned(), None);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let fixture = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let request = request_body(&stream);
        assert!(request.get("tools").is_none());
        start_sse(&mut stream);
        write!(stream, "data: [DONE]\n\n").unwrap();
        stream.flush().unwrap();
    });
    let started = dispatch(
        &runtime,
        "session/start",
        json!({"model":{
            "model":"fixture","baseUrl":base_url,"contextWindow":12000
        }}),
    )
    .response
    .unwrap();
    let session = started["result"]["sessionId"].as_str().unwrap();
    let db = rusqlite::Connection::open(temp.path().join("sessions.db")).unwrap();
    let old = json!([
        {"ID":"old_user","Role":"user","Content":"Prior request","Images":["fixture-original-image"]},
        {"ID":"old_reply","Role":"assistant","Content":format!("Raw history {}", "原始资料".repeat(3600))}
    ]);
    let seed = db
        .query_row("SELECT config FROM sessions WHERE id=?", [session], |row| {
            row.get::<_, String>(0)
        })
        .unwrap();
    let mut seed: Value = serde_json::from_str(&seed).unwrap();
    seed["modelSeesImages"] = json!("unsupported");
    seed["contextUsage"] = json!({"input":11700,"model":seed["model"]});
    db.execute(
        "UPDATE sessions SET messages=?1,config=?2 WHERE id=?3",
        [old.to_string(), seed.to_string(), session.to_owned()],
    )
    .unwrap();
    let status = dispatch(&runtime, "session/context", json!({"sessionId":session}))
        .response
        .unwrap();
    assert_eq!(status["result"]["lastInputTokens"], 11700);
    assert_eq!(status["result"]["hasImages"], true);
    // Discard the fixture image bytes before starting the model turn.
    db.execute(
        "UPDATE sessions SET messages=json_remove(messages,'$[0].Images') WHERE id=?",
        [session],
    )
    .unwrap();
    let completion = run_context_turn(&runtime, session, "Next request").await;
    assert_eq!(
        completion["params"]["error"],
        "模型没有生成可用的上下文摘要"
    );
    fixture.join().unwrap();
    let checkpoint = db
        .query_row(
            "SELECT messages FROM sessions WHERE id=?",
            [session],
            |row| row.get::<_, String>(0),
        )
        .unwrap();
    assert!(checkpoint.contains("Raw history"));
    let status = dispatch(&runtime, "session/context", json!({"sessionId":session}))
        .response
        .unwrap();
    assert_eq!(status["result"]["compactions"], 0);
}

fn context_reply(stream: &mut TcpStream, text: &str, input_tokens: i64) {
    start_sse(stream);
    send_event(
        stream,
        json!({"choices":[{"delta":{"content":text},"finish_reason":"stop"}]}),
    );
    send_event(
        stream,
        json!({"choices":[],"usage":{"prompt_tokens":input_tokens,"completion_tokens":12}}),
    );
    write!(stream, "data: [DONE]\n\n").unwrap();
    stream.flush().unwrap();
}

async fn run_context_turn(runtime: &Runtime, session: &str, text: &str) -> Value {
    run_custom_turn(runtime, json!({"sessionId":session,"text":text})).await
}

async fn run_custom_turn(runtime: &Runtime, params: Value) -> Value {
    let (events, mut incoming) = tokio::sync::mpsc::unbounded_channel();
    let pending = dispatch(runtime, "turn/start", params);
    assert!(
        pending.response.as_ref().unwrap()["error"].is_null(),
        "{:?}",
        pending.response
    );
    tokio::time::timeout(
        Duration::from_secs(8),
        pending.pending.unwrap().run(Arc::new(move |event| {
            let _ = events.send(event);
        })),
    )
    .await
    .unwrap();
    wait_event(&mut incoming, "turn/completed").await
}

#[tokio::test]
async fn desktop_model_retries_a_cut_stream_without_replaying_tools() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let runtime = Runtime::new(temp.path().join("agent"), None);
    runtime.set_desktop_policy("bypass").unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let fixture = thread::spawn(move || {
        let (mut initial, _) = listener.accept().unwrap();
        let _ = request_body(&initial);
        start_sse(&mut initial);
        send_goal_call(
            &mut initial,
            "write_file",
            json!({"path":"done.txt","content":"one write"}),
        );

        let (mut cut, _) = listener.accept().unwrap();
        let before_retry = request_body(&cut);
        let messages = before_retry["messages"].as_array().unwrap();
        assert_eq!(messages.last().unwrap()["role"], "tool");
        start_sse(&mut cut);
        send_event(
            &mut cut,
            json!({"choices":[{"delta":{"content":"Interrupted reply"}}]}),
        );
        send_event(
            &mut cut,
            json!({"choices":[{"delta":{"tool_calls":[{
                "index":0,"id":"never","type":"function","function":{
                    "name":"write_file","arguments":"{\"path\":\"never.txt\",\"content\":\"no\"}"
                }
            }]}}]}),
        );
        send_event(
            &mut cut,
            json!({"usage":{"prompt_tokens":22,"completion_tokens":3}}),
        );
        cut.flush().unwrap();
        drop(cut);

        let (mut resumed, _) = listener.accept().unwrap();
        let after_retry = request_body(&resumed);
        assert_eq!(after_retry, before_retry);
        context_reply(&mut resumed, "Final reply", 24);
    });
    let started = dispatch(
        &runtime,
        "session/start",
        json!({"model":{
        "model":"fixture","baseUrl":base_url,"apiProtocol":"chat-completions"
    },"workdir":workspace}),
    )
    .response
    .unwrap();
    let session = started["result"]["sessionId"].as_str().unwrap();
    let (events, mut incoming) = tokio::sync::mpsc::unbounded_channel();
    let pending = dispatch(
        &runtime,
        "turn/start",
        json!({"sessionId":session,"text":"Make a file"}),
    )
    .pending
    .unwrap();
    tokio::time::timeout(
        Duration::from_secs(8),
        pending.run(Arc::new(move |event| {
            let _ = events.send(event);
        })),
    )
    .await
    .unwrap();
    fixture.join().unwrap();
    let mut partial = None;
    let mut finished = None;
    let mut writes = 0;
    let mut failure_count = 0;
    while let Ok(event) = incoming.try_recv() {
        if event["method"] == "item/completed" {
            let item = &event["params"]["item"];
            if item["text"] == "Interrupted reply" {
                partial = Some(item["id"].clone());
            }
            if item["text"] == "Final reply" {
                finished = Some(item["id"].clone());
            }
            if item["kind"] == "llm" && item["toolFailed"] == true {
                assert_eq!(item["usage"]["inputTokens"], 22);
                failure_count += 1;
            }
            if item["kind"] == "toolCall" {
                writes += 1;
            }
        }
        if event["method"] == "turn/completed" {
            assert!(event["params"]["error"].is_null(), "{event}");
            assert_eq!(event["params"]["usage"]["totalTokens"], 69);
        }
    }
    assert!(partial.is_some() && finished.is_some() && partial != finished);
    assert_eq!((writes, failure_count), (1, 1));
    assert_eq!(
        std::fs::read_to_string(workspace.join("done.txt")).unwrap(),
        "one write"
    );
    assert!(!workspace.join("never.txt").exists());
    let history = dispatch(&runtime, "session/history", json!({"sessionId":session}))
        .response
        .unwrap();
    let transcript = history["result"]["items"].to_string();
    assert!(transcript.contains("Final reply"));
    assert!(!transcript.contains("Interrupted reply"));
}

#[tokio::test]
async fn desktop_model_can_interrupt_retry_after_and_does_not_retry_quota_errors() {
    for quota in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let runtime = Runtime::new(temp.path().to_owned(), None);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let fixture = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = request_body(&stream);
            let code = if quota {
                "insufficient_quota"
            } else {
                "rate_limit_exceeded"
            };
            return_http(
                &mut stream,
                "429 Too Many Requests",
                "application/json",
                &[("Retry-After", "30")],
                &json!({"error":{"code":code,"message":"fixture-only diagnostic"}}).to_string(),
            );
            listener
        });
        let session = start_goal_session(&runtime, &base_url);
        let (events, mut incoming) = tokio::sync::mpsc::unbounded_channel();
        let request = dispatch(
            &runtime,
            "turn/start",
            json!({"sessionId":session,"text":"Hello"}),
        );
        let pending = request.pending.unwrap();
        let turn = request.response.unwrap()["result"]["turnId"].clone();
        let running = tokio::spawn(pending.run(Arc::new(move |event| {
            let _ = events.send(event);
        })));
        let expected = if quota {
            "模型渠道额度不足，请检查供应商的用量和账单。"
        } else {
            let notice = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    let event = incoming.recv().await.unwrap();
                    if event["params"]["item"]["kind"] == "notice" {
                        break event;
                    }
                }
            })
            .await
            .unwrap();
            assert!(
                notice["params"]["item"]["text"]
                    .as_str()
                    .unwrap()
                    .contains("30 秒")
            );
            let result = dispatch(
                &runtime,
                "turn/interrupt",
                json!({"sessionId":session,"turnId":turn}),
            )
            .response
            .unwrap();
            assert_eq!(result["result"]["interrupted"], true);
            "已中断"
        };
        let completed = wait_event(&mut incoming, "turn/completed").await;
        assert_eq!(completed["params"]["error"], expected);
        running.await.unwrap();
        let listener = fixture.join().unwrap();
        listener.set_nonblocking(true).unwrap();
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }
}

#[tokio::test]
async fn live_snapshot_recovers_pending_approval_and_partial_answer_without_replaying_events() {
    let temporary = tempfile::tempdir().unwrap();
    let workspace = temporary.path().join("workspace");
    let runtime = Runtime::new(temporary.path().join("agent"), None).with_live_timeline();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let (release_response, finish_response) = std::sync::mpsc::channel();
    let fixture = thread::spawn(move || {
        let (mut first, _) = listener.accept().unwrap();
        let _ = request_body(&first);
        start_sse(&mut first);
        send_goal_call(
            &mut first,
            "write_file",
            json!({"path":"fixture.txt","content":"approved"}),
        );
        drop(first);
        let (mut reply, _) = listener.accept().unwrap();
        let request = request_body(&reply);
        assert_eq!(
            request["messages"].as_array().unwrap().last().unwrap()["role"],
            "tool"
        );
        start_sse(&mut reply);
        send_event(
            &mut reply,
            json!({"choices":[{"delta":{"content":"first"}}]}),
        );
        reply.flush().unwrap();
        finish_response
            .recv_timeout(Duration::from_secs(12))
            .unwrap();
        send_goal_text(&mut reply, " second", Some(15));
    });
    let response = dispatch(&runtime,"session/start",json!({"workdir":workspace,"approvalPolicy":"always","model":{"model":"fixture","baseUrl":base_url}})).response.unwrap();
    let session = response["result"]["sessionId"].as_str().unwrap();
    let pending = dispatch(
        &runtime,
        "turn/start",
        json!({"sessionId":session,"text":"Write and reply"}),
    );
    let turn = pending.response.unwrap()["result"]["turnId"].clone();
    let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
    let outgoing = sender.clone();
    let worker = tokio::spawn(pending.pending.unwrap().run(Arc::new(move |event| {
        let _ = outgoing.send(event);
    })));
    let snapshot = |id| {
        assert!(
            runtime.write_timeline_snapshot(
                json!({"id":id,"method":"session/snapshot","params":{"sessionId":session}})
                    .to_string()
                    .as_bytes(),
                &|frame| {
                    sender.send(frame).unwrap();
                }
            )
        );
    };
    let approval = wait_event(&mut events, "approval/request").await;
    snapshot(10);
    let approval_snapshot = events.recv().await.unwrap();
    assert_eq!(approval_snapshot["id"], 10);
    let result = &approval_snapshot["result"];
    assert_eq!(result["turnId"], turn);
    assert_eq!(result["approvals"], json!([approval]));
    assert_eq!(result["items"], json!([]));
    assert!(
        result["liveItems"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["kind"] == "userMessage")
    );
    dispatch(
        &runtime,
        "approval/respond",
        json!({"id":approval["id"],"approved":true}),
    );
    let delta = wait_event(&mut events, "item/delta").await;
    assert_eq!(delta["params"]["delta"], "first");
    snapshot(11);
    let live = events.recv().await.unwrap();
    assert_eq!(live["id"], 11);
    assert_eq!(live["result"]["approvals"], json!([]));
    let items = live["result"]["liveItems"].as_array().unwrap();
    assert_eq!(
        items
            .iter()
            .filter(|item| item["kind"] == "toolCall")
            .count(),
        1
    );
    assert_eq!(live["result"]["items"], json!([]));
    assert!(
        items
            .iter()
            .any(|item| item["id"] == delta["params"]["itemId"] && item["text"] == "first")
    );
    release_response.send(()).unwrap();
    assert_eq!(
        wait_event(&mut events, "item/delta").await["params"]["delta"],
        " second"
    );
    let completed = wait_event(&mut events, "turn/completed").await;
    assert!(completed["params"]["error"].is_null());
    worker.await.unwrap();
    fixture.join().unwrap();
    snapshot(12);
    let final_snapshot = events.recv().await.unwrap();
    assert_eq!(final_snapshot["id"], 12);
    assert!(final_snapshot["result"].get("turnId").is_none());
    let final_items = final_snapshot["result"]["items"].as_array().unwrap();
    assert!(
        final_items
            .iter()
            .any(|item| item["kind"] == "agentMessage" && item["text"] == "first second")
    );
    assert_eq!(
        final_items
            .iter()
            .filter(|item| item["kind"] == "toolCall")
            .count(),
        1
    );
    assert_eq!(
        std::fs::read_to_string(workspace.join("fixture.txt")).unwrap(),
        "approved"
    );
}

#[tokio::test]
async fn mobile_documents_and_workspace_audio_keep_session_scope_and_cancel_pending_reads() {
    const WAV: &[u8] = b"RIFF\x26\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x80\x3e\0\0\0\x7d\0\0\x02\0\x10\0data\x02\0\0\0\0\0";
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("private");
    let workspace = temp.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let audio = workspace.join("notes.wav");
    std::fs::write(&audio, WAV).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let fixture = thread::spawn(move || {
        for index in 0..4 {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(4)))
                .unwrap();
            let (header, bytes) = http_fixture_raw_request(&stream).unwrap();
            if index == 0 {
                assert!(header.starts_with("POST /v1/audio/transcriptions HTTP"));
                assert!(bytes.windows(WAV.len()).any(|window| window == WAV));
                return_http(
                    &mut stream,
                    "200 OK",
                    "application/json",
                    &[],
                    r#"{"text":"fixture voice transcription"}"#,
                );
                continue;
            }
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert!(
                body["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|tool| tool["function"]["name"] == "read_attachment")
            );
            let messages = body["messages"].to_string();
            assert!(messages.contains("fixture voice transcription"));
            if index == 2 {
                assert!(messages.contains("document fixture on page 2"));
                assert!(!messages.contains("unexpected stale document reply"));
                start_sse(&mut stream);
                send_answer(&mut stream, Protocol::Chat);
            } else {
                start_sse(&mut stream);
                let arguments = json!({
                    "sessionId":"forged","attachmentId":"document-from-old-storage",
                    "mode":"read","section":2,"offset":4,"limit":128
                })
                .to_string();
                writeln!(
                    stream,
                    "data: {}\n",
                    json!({"choices":[{"delta":{"tool_calls":[{
                        "index":0,"id":format!("read-{index}"),"type":"function",
                        "function":{"name":"read_attachment","arguments":arguments}
                    }]}}]})
                )
                .unwrap();
                writeln!(
                    stream,
                    "data: {}\n",
                    json!({"choices":[{"finish_reason":"tool_calls","delta":{}}]})
                )
                .unwrap();
                writeln!(stream, "data: [DONE]\n").unwrap();
            }
        }
    });
    let runtime = Runtime::new(home.clone(), Some(home.join("aiclaw.db")))
        .with_live_timeline()
        .with_mobile_attachments()
        .with_protected_paths(vec![home.clone()]);
    let provider = dispatch(
        &runtime,
        "provider/create",
        json!({
            "name":"Audio fixture","type":"openai-compatible","baseUrl":url,
            "apiKey":"fixture-mobile-audio","enabled":true
        }),
    )
    .response
    .unwrap();
    assert!(provider["error"].is_null(), "{provider}");
    let result = dispatch(
        &runtime,
        "session/start",
        json!({
            "workdir":workspace, "enableAttachments":true, "approvalPolicy":"on-write",
            "model":{"model":"fixture","baseUrl":url,"apiProtocol":"chat-completions"},
            "roles":{"stt":{"providerId":provider["result"]["id"],"model":"stt-fixture"}}
        }),
    )
    .response
    .unwrap();
    let session = result["result"]["sessionId"].as_str().unwrap();
    let outside = dispatch(
        &runtime,
        "turn/start",
        json!({
            "sessionId":session,"text":"Outside", "audioPaths":[home.join("secret.wav")]
        }),
    )
    .response
    .unwrap();
    assert!(
        outside["error"]["message"]
            .as_str()
            .unwrap()
            .contains("工作区")
    );

    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    let notify: Arc<dyn Fn(Value) + Send + Sync> = Arc::new(move |event| {
        let _ = tx.send(event);
    });
    let first = dispatch(
        &runtime,
        "turn/start",
        json!({
            "sessionId":session,"text":"Read the attached notes and voice file","audioPaths":[audio]
        }),
    );
    assert!(first.response.unwrap()["error"].is_null());
    let running = tokio::spawn(first.pending.unwrap().run(notify.clone()));
    let request = wait_event(&mut events, "attachment/request").await;
    assert_eq!(request["params"]["sessionId"], session);
    assert_eq!(
        request["params"]["attachmentId"],
        "document-from-old-storage"
    );
    assert_eq!(request["params"]["section"], 2);
    assert_eq!(request["params"]["limit"], 128);
    let snapshot = Mutex::new(Value::Null);
    let input = json!({"jsonrpc":"2.0","id":711,"method":"session/snapshot","params":{"sessionId":session}});
    assert!(
        runtime.write_timeline_snapshot(input.to_string().as_bytes(), &|frame| {
            *snapshot.lock().unwrap() = frame;
        })
    );
    assert_eq!(
        snapshot.into_inner().unwrap()["result"]["attachmentRequests"],
        json!([request])
    );
    let reply =
        json!({"id":request["id"],"result":{"text":r#"{"text":"document fixture on page 2"}"#}});
    assert!(
        runtime
            .dispatch(reply.to_string().as_bytes())
            .response
            .is_none()
    );
    tokio::time::timeout(Duration::from_secs(5), running)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        wait_event(&mut events, "turn/completed").await["params"]["error"],
        Value::Null
    );
    let history = dispatch(&runtime, "session/history", json!({"sessionId":session}))
        .response
        .unwrap();
    assert!(
        history["result"]["items"]
            .to_string()
            .contains("document fixture on page 2")
    );

    let second = dispatch(
        &runtime,
        "turn/start",
        json!({"sessionId":session,"text":"Read it again"}),
    );
    let running = tokio::spawn(second.pending.unwrap().run(notify));
    let pending = wait_event(&mut events, "attachment/request").await;
    let stopped = dispatch(
        &runtime,
        "turn/interrupt",
        json!({
            "sessionId":session,"turnId":pending["params"]["turnId"]
        }),
    )
    .response
    .unwrap();
    assert_eq!(stopped["result"]["interrupted"], true);
    let cancel = wait_event(&mut events, "host/requestCancelled").await;
    assert_eq!(cancel["params"]["id"], pending["id"]);
    let stale = json!({"id":pending["id"],"result":{"text":"unexpected stale document reply"}});
    assert!(
        runtime
            .dispatch(stale.to_string().as_bytes())
            .response
            .is_none()
    );
    tokio::time::timeout(Duration::from_secs(5), running)
        .await
        .unwrap()
        .unwrap();
    fixture.join().unwrap();
}

#[tokio::test]
async fn mobile_mail_never_starts_smtp_before_external_approval() {
    mail_never_starts_smtp_before_external_approval(false).await;
}

#[tokio::test]
async fn desktop_mail_never_starts_smtp_before_external_approval() {
    mail_never_starts_smtp_before_external_approval(true).await;
}

async fn mail_never_starts_smtp_before_external_approval(desktop: bool) {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("private");
    let model = TcpListener::bind("127.0.0.1:0").unwrap();
    let smtp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", model.local_addr().unwrap());
    let fixture = thread::spawn(move || {
        for index in 0..2 {
            let (mut stream, _) = model.accept().unwrap();
            let body = request_body(&stream);
            start_sse(&mut stream);
            if index == 0 {
                for name in [
                    "email_list",
                    "email_read",
                    "email_reply",
                    "email_send",
                    "email_attachment",
                ] {
                    assert!(
                        body["tools"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|tool| tool["function"]["name"] == name)
                    );
                }
                assert!(!body.to_string().contains("fixture-password"));
                let arguments = json!({"to":"recipient@example.org","subject":"Subject fixture","body":"hello fixture"}).to_string();
                let call = json!({"choices":[{"delta":{"tool_calls":[{
                    "index":0,"id":"outgoing","type":"function",
                    "function":{"name":"email_send","arguments":arguments}
                }]}}]});
                writeln!(stream, "data: {call}\n").unwrap();
                writeln!(
                    stream,
                    "data: {}\n",
                    json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]})
                )
                .unwrap();
                writeln!(stream, "data: [DONE]\n").unwrap();
            } else {
                assert!(body["messages"].to_string().contains("用户拒绝了这次操作"));
                send_answer(&mut stream, Protocol::Chat);
            }
        }
    });
    let runtime = Runtime::new(home.clone(), Some(home.join("aiclaw.db")));
    let runtime = if desktop {
        runtime.with_desktop_mail()
    } else {
        runtime.with_mobile_mail()
    };
    std::fs::create_dir(&home).unwrap();
    let port = smtp.local_addr().unwrap().port();
    if desktop {
        let info = dispatch(&runtime, "plugin/list", json!({}))
            .response
            .unwrap();
        let uuid = &info["result"]["plugins"][0]["uuid"];
        let saved = dispatch(&runtime,"plugin/saveEmail",json!({"uuid":uuid,"changes":{
            "address":"me@example.org","password":"fixture-password","smtp_host":"localhost","smtp_port":port.to_string()
        }})).response.unwrap();
        assert!(saved["error"].is_null(), "{saved}");
        let toggled = dispatch(
            &runtime,
            "plugin/toggle",
            json!({"uuid":uuid,"enabled":true}),
        )
        .response
        .unwrap();
        assert!(toggled["error"].is_null(), "{toggled}");
    } else {
        let config = json!({"id":1,"method":"mobile/mail/save","params":{
            "Address":"me@example.org","Password":"fixture-password","SMTPHost":"localhost","SMTPPort":port
        }});
        let saved = runtime
            .background_request(config.to_string().as_bytes(), Arc::new(|_| {}))
            .unwrap()
            .await;
        assert_eq!(saved["result"]["selected"], "me@example.org", "{saved}");
    }
    let response = dispatch(
        &runtime,
        "session/start",
        json!({
            "workdir":temp.path(),"enableEmail":!desktop,"approvalPolicy":"bypass",
            "model":{"model":"fixture","baseUrl":url,"apiProtocol":"chat-completions"}
        }),
    )
    .response
    .unwrap();
    let session = response["result"]["sessionId"].as_str().unwrap();
    let first = dispatch(
        &runtime,
        "turn/start",
        json!({"sessionId":session,"text":"Send a test message"}),
    );
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let running = tokio::spawn(first.pending.unwrap().run(Arc::new(move |frame| {
        let _ = tx.send(frame);
    })));
    let approval = wait_event(&mut rx, "approval/request").await;
    let prompt = approval["params"].to_string();
    for value in ["recipient@example.org", "Subject fixture", "hello fixture"] {
        assert!(prompt.contains(value), "{prompt}");
    }
    assert!(!prompt.contains("fixture-password"));
    assert!(
        tokio::time::timeout(Duration::from_millis(50), smtp.accept())
            .await
            .is_err()
    );
    let denied = json!({"id":approval["id"],"result":{"approved":false}});
    assert!(
        runtime
            .dispatch(denied.to_string().as_bytes())
            .response
            .is_none()
    );
    tokio::time::timeout(Duration::from_secs(5), running)
        .await
        .unwrap()
        .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(50), smtp.accept())
            .await
            .is_err()
    );
    fixture.join().unwrap();
}

#[tokio::test]
async fn code_mode_resumes_cells_and_uses_normal_approval_and_history() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("project");
    let home = temp.path().join("agent");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::write(workspace.join("large.txt"), "a".repeat(60_000) + "NESTED-TAIL").unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let fixture = thread::spawn(move || {
        let mut output_id = String::new();
        for stage in 0..13 {
            let (mut stream, _) = listener.accept().unwrap();
            let body = request_body(&stream);
            assert_eq!(
                body["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|tool| tool["function"]["name"].as_str().unwrap())
                    .collect::<Vec<_>>(),
                ["exec", "wait", "tool_search", "tool_describe", "read_tool_output", "context_archive"]
            );
            let messages = body["messages"].as_array().unwrap();
            if stage >= 11 {
                let instructions = messages[0]["content"].as_str().unwrap();
                assert!(instructions.contains("Reply in English by default"));
                assert!(!instructions.contains("Reply in Simplified Chinese by default"));
            }
            let result = messages.last().unwrap()["content"].as_str().unwrap();
            start_sse(&mut stream);
            let next = match stage {
                0 => Some((
                    "exec",
                    json!({
                        "title":"Write and verify a fixture",
                        "code":r#"
                        const info = await tools.tool_describe({ name: 'write_file' });
                        if (!info.tools[0].inputSchema.properties.path) throw new Error('missing schema');
                        store('attempts', (load('attempts') ?? 0) + 1);
                        await tools.write_file({path:'proof.txt',content:'exactly once'});
                        notify('phase one');
                        await new Promise(resolve => setTimeout(resolve, 20));
                        const result = await tools.read_file({path:'proof.txt'});
                        return result.text;
                    "#,
                        "yield_time_ms":5000
                    }),
                )),
                1 => {
                    assert!(result.contains("phase one"), "{result}");
                    assert!(
                        result.contains("Script running with cell ID cell_1"),
                        "{result}"
                    );
                    Some(("wait", json!({"cell_id":"cell_1","yield_time_ms":5000})))
                }
                2 => {
                    assert_eq!(result, "exactly once");
                    None
                }
                3 => Some((
                    "exec",
                    json!({"title":"Check saved script state","code":"return {attempts:load('attempts')};"}),
                )),
                4 => {
                    assert_eq!(
                        serde_json::from_str::<Value>(result).unwrap(),
                        json!({"attempts":1})
                    );
                    Some((
                        "exec",
                        json!({
                            "title":"Start a cancellable worker",
                            "code":"notify('waiting'); await new Promise(resolve => setTimeout(resolve, 60000));",
                            "yield_time_ms":5000
                        }),
                    ))
                }
                5 => {
                    assert!(result.contains("waiting"), "{result}");
                    assert!(result.contains("cell_2"), "{result}");
                    Some(("wait", json!({"cell_id":"cell_2","terminate":true})))
                }
                6 => {
                    assert_eq!(result, "Code Mode 脚本已停止");
                    Some((
                        "exec",
                        json!({"title":"Produce a large output", "code":"return '文'.repeat(100000) + 'TAIL';", "max_output_tokens": 10}),
                    ))
                }
                7 => {
                    assert!(result.contains("retained_complete=true"), "{result}");
                    assert!(!result.contains("TAIL"), "{result}");
                    output_id = result.split_once("output_id=").unwrap().1[..32].to_owned();
                    Some((
                        "read_tool_output",
                        json!({"output_id":output_id,"offset":299997,"limit":5}),
                    ))
                }
                8 => {
                    let page: Value = serde_json::from_str(result).unwrap();
                    assert_eq!(
                        page,
                        json!({
                            "text":"文TA", "offset":299997, "nextOffset":300002,
                            "totalBytes":300004, "hasMore":true, "complete":true
                        })
                    );
                    Some(("exec", json!({
                        "title":"Return just a slice of a large child result",
                        "code":"const result = await tools.read_file({path:'large.txt'}); return result.text.slice(0,30);"
                    })))
                }
                9 => {
                    assert!(result.starts_with(&"a".repeat(30)), "{result}");
                    assert!(!result.contains("NESTED-TAIL"), "{result}");
                    let child_id = &result.split_once("output_id=").unwrap().1[..32];
                    Some(("read_tool_output",json!({"output_id":child_id,"offset":59_999,"limit":128})))
                }
                10 => {
                    let page: Value = serde_json::from_str(result).unwrap();
                    assert!(page["text"].as_str().unwrap().contains("NESTED-TAIL"), "{page}");
                    assert_eq!(page["hasMore"], false);
                    assert_eq!(page["complete"], true);
                    None
                }
                11 => Some((
                    "exec",
                    json!({
                        "title":"Read the retained tail after reopening",
                        "code":format!("return await tools.read_tool_output({{output_id:'{output_id}',offset:300002}});")
                    }),
                )),
                _ => {
                    let page: Value = serde_json::from_str(result).unwrap();
                    assert_eq!(page["text"], "IL");
                    assert_eq!(page["hasMore"], false);
                    None
                }
            };
            if let Some((name, arguments)) = next {
                send_event(
                    &mut stream,
                    json!({"choices":[{"delta":{"tool_calls":[
                    {"index":0,"id":format!("code-fixture-{stage}"),"type":"function","function":{"name":name,"arguments":arguments.to_string()}}
                ]},"finish_reason":"tool_calls"}]}),
                );
                write!(stream, "data: [DONE]\n\n").unwrap();
            } else {
                send_answer(&mut stream, Protocol::Chat);
            }
        }
    });

    let runtime = Runtime::new(home.clone(), None).with_code_worker(std::path::PathBuf::from(
        env!("CARGO_BIN_EXE_aiclaw-app-server"),
    ));
    let start = dispatch(
        &runtime,
        "session/start",
        json!({
            "workdir":workspace,"codeMode":true,"approvalPolicy":"always",
            "model":{"model":"fixture","baseUrl":base_url}
        }),
    )
    .response
    .unwrap();
    let session = start["result"]["sessionId"].as_str().unwrap().to_owned();
    assert_eq!(
        start["result"]["tools"],
        json!(["exec", "wait", "tool_search", "tool_describe", "read_tool_output", "context_archive"])
    );
    let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
    let notify: Arc<dyn Fn(Value) + Send + Sync> = Arc::new(move |event| {
        let _ = sender.send(event);
    });
    let turn = dispatch(
        &runtime,
        "turn/start",
        json!({"sessionId":session,"text":"Use the script"}),
    );
    let worker = tokio::spawn(turn.pending.unwrap().run(notify.clone()));
    let approval = wait_event(&mut events, "approval/request").await;
    assert!(!workspace.join("proof.txt").exists());
    let accepted = dispatch(
        &runtime,
        "approval/respond",
        json!({"id":approval["id"],"approved":true}),
    )
    .response
    .unwrap();
    assert_eq!(accepted["result"]["accepted"], true);
    tokio::time::timeout(Duration::from_secs(5), worker)
        .await
        .unwrap()
        .unwrap();

    let resumed = dispatch(
        &runtime,
        "session/resume",
        json!({"sessionId":session,"refresh":{"codeMode":true}}),
    )
    .response
    .unwrap();
    assert!(resumed["error"].is_null(), "{resumed}");
    let turn = dispatch(
        &runtime,
        "turn/start",
        json!({"sessionId":session,"text":"Check retained state"}),
    );
    tokio::time::timeout(
        Duration::from_secs(5),
        turn.pending.unwrap().run(notify.clone()),
    )
    .await
    .unwrap();
    drop(runtime);

    let reopened = Runtime::new(home, None).with_code_worker(std::path::PathBuf::from(env!(
        "CARGO_BIN_EXE_aiclaw-app-server"
    )));
    reopened.set_desktop_chat_preferences(true, true);
    assert!(
        dispatch(
            &reopened,
            "session/resume",
            json!({"sessionId":session,"refresh":{"codeMode":false,"locale":"zh-CN"}}),
        )
        .response
        .unwrap()["error"]
            .is_null()
    );
    let turn = dispatch(
        &reopened,
        "turn/start",
        json!({"sessionId":session,"text":"Read the end of the retained output"}),
    );
    tokio::time::timeout(Duration::from_secs(5), turn.pending.unwrap().run(notify))
        .await
        .unwrap();
    fixture.join().unwrap();

    let history = dispatch(&reopened, "session/history", json!({"sessionId":session}))
        .response
        .unwrap();
    let items = history["result"]["items"].as_array().unwrap();
    for (tool, parent_tool) in [("write_file", "exec"), ("read_file", "wait")] {
        let child = items.iter().find(|item| item["toolName"] == tool).unwrap();
        let parent = items
            .iter()
            .find(|item| item["id"] == child["parentId"])
            .unwrap();
        assert_eq!(parent["toolName"], parent_tool);
    }
    assert_eq!(
        std::fs::read_to_string(workspace.join("proof.txt")).unwrap(),
        "exactly once"
    );
}

#[tokio::test]
async fn code_mode_joins_workers_before_turn_completion_and_cancels_pending_writes() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("work");
    std::fs::create_dir(&workspace).unwrap();
    let runtime = Runtime::new(root.path().join("agent"), None).with_code_worker(
        std::path::PathBuf::from(env!("CARGO_BIN_EXE_aiclaw-app-server")),
    );
    let model = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", model.local_addr().unwrap());
    let fixture = thread::spawn(move || {
        for step in 0..3 {
            let (mut stream, _) = model.accept().unwrap();
            let request = request_body(&stream);
            start_sse(&mut stream);
            if step == 1 {
                let last = request["messages"].as_array().unwrap().last().unwrap();
                assert!(
                    last["content"]
                        .as_str()
                        .unwrap()
                        .contains("Script running with cell ID")
                );
                send_answer(&mut stream, Protocol::Chat);
                continue;
            }
            let code = if step == 0 {
                "notify('ready'); await tools.write_file({path:'abandoned.txt',content:'late write'});"
            } else {
                "await tools.write_file({path:'interrupted.txt',content:'late write'});"
            };
            let arguments =
                json!({"title":"Check cell cancellation","code":code,"yield_time_ms":5000});
            send_event(
                &mut stream,
                json!({"choices":[{"delta":{"tool_calls":[
                {"index":0,"id":format!("cell-cancellation-{step}"),"type":"function","function":{
                    "name":"exec","arguments":arguments.to_string()
                }}
            ]},"finish_reason":"tool_calls"}]}),
            );
            write!(stream, "data: [DONE]\n\n").unwrap();
        }
    });
    let new_session = || {
        dispatch(
            &runtime,
            "session/start",
            json!({
                "workdir":workspace,"codeMode":true,"approvalPolicy":"always",
                "model":{"model":"fixture","baseUrl":url}
            }),
        )
        .response
        .unwrap()["result"]["sessionId"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    for user_interrupt in [false, true] {
        let session = new_session();
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let notify: Arc<dyn Fn(Value) + Send + Sync> = Arc::new(move |event| {
            let _ = sender.send(event);
        });
        let turn = dispatch(
            &runtime,
            "turn/start",
            json!({"sessionId":session,"text":"run script"}),
        );
        let id = turn.response.unwrap()["result"]["turnId"]
            .as_str()
            .unwrap()
            .to_owned();
        let worker = tokio::spawn(turn.pending.unwrap().run(notify));

        if user_interrupt {
            let approval = wait_event(&mut events, "approval/request").await;
            let reply = dispatch(
                &runtime,
                "turn/interrupt",
                json!({"sessionId":session,"turnId":id}),
            )
            .response
            .unwrap();
            assert!(reply["error"].is_null(), "{reply}");
            let canceled = wait_event(&mut events, "host/requestCancelled").await;
            assert_eq!(canceled["params"]["id"], approval["id"]);
            let completed = wait_event(&mut events, "turn/completed").await;
            assert_eq!(completed["params"]["error"], "已中断");
            let late = dispatch(
                &runtime,
                "approval/respond",
                json!({"id":approval["id"],"approved":true}),
            )
            .response
            .unwrap();
            assert_ne!(late["result"]["accepted"], true, "{late}");
        } else {
            let completed = wait_event(&mut events, "turn/completed").await;
            assert!(
                completed["params"]["error"]
                    .as_str()
                    .unwrap()
                    .contains("仍有 Code Mode 脚本在运行")
            );
        }
        tokio::time::timeout(Duration::from_secs(5), worker)
            .await
            .unwrap()
            .unwrap();
    }
    let db = rusqlite::Connection::open(root.path().join("agent/sessions.db")).unwrap();
    let uncertain: u32 = db
        .query_row(
            "SELECT COUNT(*) FROM submissions WHERE state='uncertain'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(uncertain, 2);
    assert!(!workspace.join("abandoned.txt").exists());
    assert!(!workspace.join("interrupted.txt").exists());
    fixture.join().unwrap();
}

#[tokio::test]
async fn code_mode_emits_mcp_images_and_approved_media_that_survives_reopening() {
    use base64::{Engine, engine::general_purpose::STANDARD};

    const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+s2ZsAAAAASUVORK5CYII=";
    const WAV: &[u8] = b"RIFF\x26\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x80\x3e\0\0\0\x7d\0\0\x02\0\x10\0data\x02\0\0\0\0\0";
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("work");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::write(workspace.join("input.wav"), WAV).unwrap();
    let media_server = TcpListener::bind("127.0.0.1:0").unwrap();
    let remote_url = format!("http://{}/mcp", media_server.local_addr().unwrap());
    let mcp = thread::spawn(move || {
        loop {
            let (mut stream, _) = media_server.accept().unwrap();
            let (header, request) = http_fixture_request(&stream).unwrap();
            if !header.starts_with("POST") {
                return_http(&mut stream, "405 Method Not Allowed", "text/plain", &[], "");
                continue;
            }
            let method = request["method"].as_str().unwrap();
            let body = match method {
                "initialize" => {
                    json!({"protocolVersion":"2025-11-25","capabilities":{"tools":{}},"serverInfo":{"name":"media","version":"1"}})
                }
                "notifications/initialized" => {
                    return_http(&mut stream, "202 Accepted", "text/plain", &[], "");
                    continue;
                }
                "tools/list" => {
                    json!({"tools":[{"name":"picture_metadata","inputSchema":{"type":"object"},"annotations":{"readOnlyHint":true}}]})
                }
                "tools/call" => json!({
                    "content":[{"type":"image","data":PNG,"mimeType":"image/png"}],
                    "structuredContent":{"fixture":true}
                }),
                other => panic!("unexpected MCP method {other}"),
            };
            let response = json!({"jsonrpc":"2.0","id":request["id"],"result":body});
            return_http(
                &mut stream,
                "200 OK",
                "application/json",
                &[],
                &response.to_string(),
            );
            if method == "tools/call" {
                break;
            }
        }
    });
    let settings = root.path().join("mcp-servers.json");
    std::fs::write(
        &settings,
        json!([{
            "id":"media","label":"media","enabled":true,"transport":"http","url":remote_url
        }])
        .to_string(),
    )
    .unwrap();

    let provider = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", provider.local_addr().unwrap());
    let fixture = thread::spawn(move || {
        let (mut stream, _) = provider.accept().unwrap();
        let _ = request_body(&stream);
        start_sse(&mut stream);
        let arguments = json!({
            "title":"Emit media",
            "code":r#"
                const match = await tools.tool_search({query:'picture_metadata'});
                const result = await tools[match.tools[0].name]({});
                if (!result.structuredContent.fixture) throw new Error('missing MCP structured content');
                image(result.content[0]);
                generatedImage({image_url:'data:image/png;base64,' + result.content[0].data,output_hint:'Saved picture'});
                audio({path:'input.wav',mimeType:'audio/wav',output_hint:'Saved recording'});
                let refused = false;
                try { image('https://invalid.example/image.png'); } catch { refused = true; }
                if (!refused) throw new Error('accepted a remote URL');
                return 'text-output';
            "#,
        });
        send_event(
            &mut stream,
            json!({"choices":[{"delta":{"tool_calls":[
            {"index":0,"id":"media-fixture","type":"function","function":{"name":"exec","arguments":arguments.to_string()}}
        ]},"finish_reason":"tool_calls"}]}),
        );
        write!(stream, "data: [DONE]\n\n").unwrap();
        drop(stream);

        let (mut stream, _) = provider.accept().unwrap();
        let body = request_body(&stream);
        let messages = body["messages"].as_array().unwrap();
        let tool = messages
            .iter()
            .rev()
            .find(|message| message["role"] == "tool")
            .unwrap();
        let output = tool["content"].as_str().unwrap();
        assert!(
            output.contains("text-output")
                && output.contains("Saved recording")
                && output.contains("Saved picture"),
            "{output}"
        );
        assert!(
            messages
                .iter()
                .any(|message| message["content"][1]["image_url"]["url"]
                    == format!("data:image/png;base64,{PNG}"))
        );
        assert!(!body.to_string().contains("data:audio/"));
        start_sse(&mut stream);
        send_answer(&mut stream, Protocol::Chat);
        drop(stream);

        for model in ["fixture", "text-only"] {
            let (mut stream, _) = provider.accept().unwrap();
            let body = request_body(&stream);
            assert_eq!(body["model"], model);
            let messages = body["messages"].as_array().unwrap();
            let tool = messages
                .iter()
                .position(|message| message["tool_call_id"] == "media-fixture")
                .unwrap();
            if model == "fixture" {
                let preview = &messages[tool + 1];
                assert_eq!(preview["role"], "user");
                assert_eq!(
                    preview["content"][1]["image_url"]["url"],
                    format!("data:image/png;base64,{PNG}")
                );
            } else {
                assert!(
                    !messages.iter().any(|message| {
                        message["content"].as_array().is_some_and(|content| {
                            content.iter().any(|part| part["type"] == "image_url")
                        })
                    }),
                    "text-only model received an image"
                );
            }
            assert!(!body.to_string().contains("data:audio/"));
            start_sse(&mut stream);
            send_answer(&mut stream, Protocol::Chat);
        }
    });
    let home = root.path().join("agent");
    let runtime = Runtime::new(home.clone(), None)
        .with_mcp_config(settings)
        .with_code_worker(std::path::PathBuf::from(env!(
            "CARGO_BIN_EXE_aiclaw-app-server"
        )));
    let session = dispatch(
        &runtime,
        "session/start",
        json!({
            "workdir":workspace,"codeMode":true,"approvalPolicy":"always",
            "model":{"model":"fixture","baseUrl":base,"capabilities":{"vision":"supported"}}
        }),
    )
    .response
    .unwrap()["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
    let turn = dispatch(
        &runtime,
        "turn/start",
        json!({"sessionId":session,"text":"Use the media"}),
    );
    let worker = tokio::spawn(turn.pending.unwrap().run(Arc::new(move |event| {
        let _ = sender.send(event);
    })));

    for expected_files in 0..2 {
        let approval = wait_event(&mut events, "approval/request").await;
        assert_eq!(approval["params"]["kind"], "write");
        assert_eq!(
            std::fs::read_dir(workspace.join("generated"))
                .map(|dir| dir.count())
                .unwrap_or(0),
            expected_files
        );
        assert_eq!(
            dispatch(
                &runtime,
                "approval/respond",
                json!({"id":approval["id"],"approved":true})
            )
            .response
            .unwrap()["result"]["accepted"],
            true
        );
    }
    let completed = wait_event(&mut events, "item/completed").await;
    assert_eq!(completed["params"]["item"]["toolName"], "exec");
    let content = completed["params"]["item"]["content"].as_array().unwrap();
    assert_eq!(
        content
            .iter()
            .map(|it| it["type"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["image", "generatedImage", "audio"]
    );
    let paths = completed["params"]["item"]["artifacts"].as_array().unwrap();
    assert_eq!(
        std::fs::read(workspace.join(paths[0].as_str().unwrap())).unwrap(),
        STANDARD.decode(PNG).unwrap()
    );
    assert_eq!(
        std::fs::read(workspace.join(paths[1].as_str().unwrap())).unwrap(),
        WAV
    );
    assert!(wait_event(&mut events, "turn/completed").await["params"]["error"].is_null());
    tokio::time::timeout(Duration::from_secs(5), worker)
        .await
        .unwrap()
        .unwrap();
    mcp.join().unwrap();

    drop(runtime);
    std::fs::remove_file(workspace.join("input.wav")).unwrap();
    let reopened = Runtime::new(home, None);
    let history = dispatch(&reopened, "session/history", json!({"sessionId":session}))
        .response
        .unwrap();
    let item = history["result"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["toolName"] == "exec")
        .unwrap();
    assert_eq!(item["content"], json!(content));
    assert_eq!(item["artifacts"], json!(paths));

    let resume = dispatch(
        &reopened,
        "session/resume",
        json!({"sessionId":session,"refresh":{}}),
    )
    .response
    .unwrap();
    assert!(resume["error"].is_null(), "{resume}");
    for text_only in [false, true] {
        if text_only {
            let change = dispatch(&reopened, "session/configure", json!({
                "sessionId":session,"model":{"model":"text-only","baseUrl":base,"capabilities":{"vision":"unsupported"}}
            })).response.unwrap();
            assert!(change["error"].is_null(), "{change}");
        }
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let turn = dispatch(
            &reopened,
            "turn/start",
            json!({"sessionId":session,"text":"Describe the earlier image"}),
        );
        assert!(turn.response.unwrap()["error"].is_null());
        let worker = tokio::spawn(turn.pending.unwrap().run(Arc::new(move |event| {
            let _ = sender.send(event);
        })));
        assert!(wait_event(&mut events, "turn/completed").await["params"]["error"].is_null());
        tokio::time::timeout(Duration::from_secs(5), worker)
            .await
            .unwrap()
            .unwrap();
    }
    fixture.join().unwrap();
}

#[tokio::test]
async fn view_image_bounds_workspace_files_and_routes_to_supported_vision_models() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use image::{ImageEncoder, Rgb, codecs::png::PngEncoder};

    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("work");
    std::fs::create_dir(&workspace).unwrap();
    let (width, height) = (2048, 512);
    let rgba = image::ImageBuffer::from_pixel(width, height, Rgb([30u8, 90, 160]));
    let mut png = Vec::new();
    PngEncoder::new(&mut png)
        .write_image(&rgba, width, height, image::ExtendedColorType::Rgb8)
        .unwrap();
    std::fs::write(workspace.join("screen.png"), &png).unwrap();
    std::fs::write(temp.path().join("outside.png"), &png).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(
        temp.path().join("outside.png"),
        workspace.join("linked.png"),
    )
    .unwrap();

    fn preview(messages: &[Value]) -> Option<Vec<u8>> {
        let url = messages.iter().find_map(|message| {
            message["content"]
                .as_array()?
                .iter()
                .find_map(|part| part["image_url"]["url"].as_str())
        })?;
        let value = url.strip_prefix("data:image/jpeg;base64,").unwrap();
        Some(STANDARD.decode(value).unwrap())
    }
    let model = TcpListener::bind("127.0.0.1:0").unwrap();
    let vision = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", model.local_addr().unwrap());
    let vision_base = format!("http://{}/v1", vision.local_addr().unwrap());
    let visual_fixture = thread::spawn(move || {
        let (mut stream, _) = vision.accept().unwrap();
        let request = request_body(&stream);
        assert_eq!(request["model"], "vision");
        let jpeg = preview(request["messages"].as_array().unwrap()).unwrap();
        let image = image::load_from_memory(&jpeg).unwrap();
        assert_eq!((image.width(), image.height()), (1568, 392));
        start_sse(&mut stream);
        send_event(
            &mut stream,
            json!({
                "choices":[{"delta":{"content":"Blue benchmark screenshot"},"finish_reason":"stop"}],
                "usage":{"prompt_tokens":11,"completion_tokens":3,"total_tokens":14}
            }),
        );
        write!(stream, "data: [DONE]\n\n").unwrap();
    });
    let main_fixture = thread::spawn(move || {
        for step in 0..5 {
            let (mut stream, _) = model.accept().unwrap();
            let body = request_body(&stream);
            let messages = body["messages"].as_array().unwrap();
            assert!(
                body["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|tool| tool["function"]["name"] == "view_image")
            );
            start_sse(&mut stream);
            if [0, 1, 3].contains(&step) {
                if step == 1 {
                    let results: Vec<_> = messages
                        .iter()
                        .filter(|message| message["role"] == "tool")
                        .collect();
                    assert!(
                        results.iter().all(|message| message["content"]
                            .as_str()
                            .unwrap()
                            .starts_with("错误："))
                    );
                    assert!(preview(messages).is_none());
                }
                let paths = if step == 0 {
                    if cfg!(unix) {
                        vec!["../outside.png", "linked.png"]
                    } else {
                        vec!["../outside.png"]
                    }
                } else {
                    vec!["screen.png"]
                };
                let calls: Vec<_> = paths.into_iter().enumerate().map(|(index, path)| json!({
                    "index":index,"id":format!("view-{step}-{index}"),"type":"function",
                    "function":{"name":"view_image","arguments":json!({"path":path}).to_string()}
                })).collect();
                send_event(
                    &mut stream,
                    json!({"choices":[{"delta":{"tool_calls":calls},"finish_reason":"tool_calls"}]}),
                );
                write!(stream, "data: [DONE]\n\n").unwrap();
            } else {
                let result = messages
                    .iter()
                    .rev()
                    .find(|message| message["role"] == "tool")
                    .unwrap()["content"]
                    .as_str()
                    .unwrap();
                assert!(
                    result.contains("原图 2048×512") && result.contains("预览 1568×392"),
                    "{result}"
                );
                if step == 2 {
                    let jpeg = preview(messages).unwrap();
                    assert_eq!(&jpeg[..3], [0xff, 0xd8, 0xff]);
                    assert_eq!(image::load_from_memory(&jpeg).unwrap().width(), 1568);
                } else {
                    assert!(preview(messages).is_none());
                    assert!(result.contains("Blue benchmark screenshot"), "{result}");
                }
                send_answer(&mut stream, Protocol::Chat);
            }
        }
    });

    let home = temp.path().join("agent");
    let runtime = Runtime::new(home.clone(), Some(temp.path().join("config/aiclaw.db")));
    let configured = dispatch(
        &runtime,
        "provider/create",
        json!({
            "name":"Vision fixture","type":"openai-compatible","baseUrl":vision_base,
            "apiKey":"fixture","enabled":true
        }),
    )
    .response
    .unwrap();
    assert!(configured["error"].is_null(), "{configured}");
    runtime.set_desktop_roles(Some(json!({
        "vision":{"providerId":configured["result"]["id"],"model":"vision"}
    })));
    for capability in ["supported", "unsupported"] {
        let session = dispatch(&runtime, "session/start", json!({
            "workdir":workspace, "model":{"model":capability,"baseUrl":base,"capabilities":{"vision":capability}}
        })).response.unwrap()["result"]["sessionId"].as_str().unwrap().to_owned();
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let turn = dispatch(
            &runtime,
            "turn/start",
            json!({"sessionId":session,"text":"Check the existing screenshot"}),
        );
        assert!(turn.response.unwrap()["error"].is_null());
        let job = tokio::spawn(turn.pending.unwrap().run(Arc::new(move |event| {
            let _ = sender.send(event);
        })));
        let completed = wait_event(&mut events, "turn/completed").await;
        assert!(completed["params"]["error"].is_null(), "{completed}");
        if capability == "unsupported" {
            assert_eq!(completed["params"]["usage"]["totalTokens"], 33);
        }
        tokio::time::timeout(Duration::from_secs(6), job)
            .await
            .unwrap()
            .unwrap();
        let history = dispatch(&runtime, "session/history", json!({"sessionId":session}))
            .response
            .unwrap();
        let media = history["result"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .find_map(|item| {
                (item["toolName"] == "view_image")
                    .then_some(item["content"].as_array())
                    .flatten()
            })
            .unwrap();
        assert_eq!(media[0]["hint"], "screen.png");
        assert!(
            media[0]["url"]
                .as_str()
                .unwrap()
                .starts_with("data:image/jpeg;base64,")
        );
    }
    main_fixture.join().unwrap();
    visual_fixture.join().unwrap();
}

#[tokio::test]
async fn code_mode_runs_independent_reads_concurrently_but_waits_for_write_approval() {
    let temp = tempfile::tempdir().unwrap();
    let remote = TcpListener::bind("127.0.0.1:0").unwrap();
    let remote_url = format!("http://{}/mcp", remote.local_addr().unwrap());
    let (requests, observed) = tokio::sync::mpsc::unbounded_channel();
    let mcp = thread::spawn(move || {
        let mut first_read = None;
        let mut written = false;
        loop {
            let (mut stream, _) = remote.accept().unwrap();
            let (header, request) = http_fixture_request(&stream).unwrap();
            if !header.starts_with("POST") {
                return_http(&mut stream, "405 Method Not Allowed", "text/plain", &[], "");
                continue;
            }
            let method = request["method"].as_str().unwrap();
            let result = match method {
                "initialize" => json!({
                    "protocolVersion":"2025-11-25","capabilities":{"tools":{}},
                    "serverInfo":{"name":"parallel fixture","version":"1"}
                }),
                "notifications/initialized" => {
                    return_http(&mut stream, "202 Accepted", "text/plain", &[], "");
                    continue;
                }
                "tools/list" => json!({"tools":[
                    {"name":"read_parallel_fixture","inputSchema":{"type":"object"},"annotations":{"readOnlyHint":true}},
                    {"name":"mutate_parallel_fixture","inputSchema":{"type":"object"}}
                ]}),
                "tools/call" => {
                    let name = request["params"]["name"].as_str().unwrap();
                    let label = request["params"]["arguments"]["label"]
                        .as_str()
                        .unwrap_or("");
                    requests.send((name.to_owned(), label.to_owned())).unwrap();
                    if name == "mutate_parallel_fixture" {
                        assert!(first_read.is_none(), "write overlapped a read");
                        assert!(!written);
                        written = true;
                        json!({"content":[{"type":"text","text":"write completed"}]})
                    } else if label == "after" {
                        assert!(written, "a later read overtook the write");
                        json!({"content":[{"type":"text","text":"after write"}]})
                    } else if let Some((mut pending_stream, pending_id, pending_label)) =
                        first_read.take()
                    {
                        assert_ne!(label, pending_label);
                        assert!(!written, "reads must both precede the write");
                        let later = json!({"jsonrpc":"2.0","id":request["id"],"result":{"content":[{"type":"text","text":label}]}});
                        return_http(
                            &mut stream,
                            "200 OK",
                            "application/json",
                            &[],
                            &later.to_string(),
                        );
                        let earlier = json!({"jsonrpc":"2.0","id":pending_id,"result":{"content":[{"type":"text","text":pending_label}]}});
                        return_http(
                            &mut pending_stream,
                            "200 OK",
                            "application/json",
                            &[],
                            &earlier.to_string(),
                        );
                        continue;
                    } else {
                        // A serialized implementation cannot reach the second request while this reply is held.
                        first_read = Some((stream, request["id"].clone(), label.to_owned()));
                        continue;
                    }
                }
                method => panic!("unexpected MCP request {method}"),
            };
            let response = json!({"jsonrpc":"2.0","id":request["id"],"result":result});
            return_http(
                &mut stream,
                "200 OK",
                "application/json",
                &[],
                &response.to_string(),
            );
            if request["params"]["arguments"]["label"] == "after" {
                break;
            }
        }
    });
    let settings = temp.path().join("mcp.json");
    std::fs::write(
        &settings,
        json!([{
            "id":"parallel","label":"parallel","enabled":true,"transport":"http","url":remote_url
        }])
        .to_string(),
    )
    .unwrap();
    let model = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", model.local_addr().unwrap());
    let fixture = thread::spawn(move || {
        let (mut stream, _) = model.accept().unwrap();
        let _ = request_body(&stream);
        start_sse(&mut stream);
        let arguments = json!({
            "title":"Read concurrently and then update",
            "code":r#"
                const read = (await tools.tool_search({query:'read_parallel_fixture'})).tools[0];
                const write = (await tools.tool_search({query:'mutate_parallel_fixture'})).tools[0];
                if (!read.parallelRead || write.parallelRead) throw new Error('invalid tool concurrency');
                const first = tools[read.name]({label:'first'});
                const second = tools[read.name]({label:'second'});
                const change = tools[write.name]({});
                const after = tools[read.name]({label:'after'});
                return await Promise.all([first, second, change, after]);
            "#,
        });
        send_event(
            &mut stream,
            json!({"choices":[{"delta":{"tool_calls":[
            {"index":0,"type":"function","id":"parallel-script","function":{"name":"exec","arguments":arguments.to_string()}}
        ]},"finish_reason":"tool_calls"}]}),
        );
        write!(stream, "data: [DONE]\n\n").unwrap();
        drop(stream);

        let (mut stream, _) = model.accept().unwrap();
        let body = request_body(&stream);
        let actual = body["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(actual).unwrap(),
            json!(["first", "second", "write completed", "after write"])
        );
        start_sse(&mut stream);
        send_answer(&mut stream, Protocol::Chat);
    });
    let runtime = Runtime::new(temp.path().join("agent"), None)
        .with_mcp_config(settings)
        .with_code_worker(std::path::PathBuf::from(env!(
            "CARGO_BIN_EXE_aiclaw-app-server"
        )));
    let session = dispatch(&runtime, "session/start", json!({
        "codeMode":true,"approvalPolicy":"always","model":{"model":"parallel-model","baseUrl":base}
    })).response.unwrap()["result"]["sessionId"].as_str().unwrap().to_owned();
    let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
    let turn = dispatch(
        &runtime,
        "turn/start",
        json!({"sessionId":session,"text":"Read independently and update"}),
    );
    let running = tokio::spawn(turn.pending.unwrap().run(Arc::new(move |value| {
        let _ = sender.send(value);
    })));
    let mut observed = observed;
    let approval = wait_event(&mut events, "approval/request").await;
    let mut reads = [
        observed.try_recv().unwrap().1,
        observed.try_recv().unwrap().1,
    ];
    reads.sort();
    assert_eq!(reads, ["first", "second"]);
    assert!(observed.try_recv().is_err(), "write preceded approval");
    assert_eq!(
        dispatch(
            &runtime,
            "approval/respond",
            json!({"id":approval["id"],"approved":true})
        )
        .response
        .unwrap()["result"]["accepted"],
        true
    );
    assert!(wait_event(&mut events, "turn/completed").await["params"]["error"].is_null());
    tokio::time::timeout(Duration::from_secs(5), running)
        .await
        .unwrap()
        .unwrap();
    fixture.join().unwrap();
    mcp.join().unwrap();
    let history = dispatch(&runtime, "session/history", json!({"sessionId":session}))
        .response
        .unwrap();
    let items = history["result"]["items"].as_array().unwrap();
    let exec = items
        .iter()
        .find(|item| item["toolName"] == "exec")
        .unwrap();
    let children: Vec<_> = items
        .iter()
        .filter(|item| item["parentId"] == exec["id"])
        .collect();
    assert_eq!(
        children
            .iter()
            .map(|item| item["toolResult"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["first", "second", "write completed", "after write"]
    );
    assert!(
        children
            .windows(2)
            .all(|pair| pair[0]["seq"].as_u64() < pair[1]["seq"].as_u64())
    );
}

#[tokio::test]
async fn desktop_browser_navigates_after_approval_captures_images_and_closes_on_interrupt() {
    use aiclaw_app_server::browser::{Action, BrowserCapture, BrowserHost, BrowserResult};
    use image::{ImageEncoder, codecs::png::PngEncoder};

    struct Browser {
        calls: Mutex<Vec<String>>,
        opened: tokio::sync::Notify,
        closed: Mutex<Vec<String>>,
    }

    impl BrowserHost for Browser {
        fn enabled(&self) -> bool {
            true
        }

        fn action<'a>(&'a self, session: &'a str, action: Action) -> BrowserResult<'a> {
            Box::pin(async move {
                let Action::Navigate(url) = action else { panic!("unexpected action {action:?}") };
                self.calls.lock().unwrap().push(format!("{session} {url}"));
                self.opened.notify_one();
                if url.path() == "/wait" {
                    std::future::pending::<()>().await;
                }
                Ok("fixture visible page".into())
            })
        }

        fn close(&self, session: &str) {
            self.closed.lock().unwrap().push(session.into());
        }

        fn supports_capture(&self) -> bool {
            true
        }

        fn capture<'a>(&'a self, _session: &'a str) -> BrowserCapture<'a> {
            Box::pin(async {
                let mut png = Vec::new();
                PngEncoder::new(&mut png)
                    .write_image(&[33, 66, 99].repeat(12), 4, 3, image::ExtendedColorType::Rgb8)
                    .unwrap();
                Ok(png)
            })
        }
    }

    let home = tempfile::tempdir().unwrap();
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}/v1", server.local_addr().unwrap());
    let model = thread::spawn(move || {
        for index in 0..4 {
            let (mut stream, _) = server.accept().unwrap();
            let body = request_body(&stream);
            for name in ["browser_navigate", "browser_screenshot"] {
                assert!(body["tools"].as_array().unwrap().iter()
                    .any(|tool| tool["function"]["name"] == name));
            }
            start_sse(&mut stream);
            if index == 1 {
                assert!(body.to_string().contains("fixture visible page"));
            }
            if index == 2 {
                let messages = body["messages"].as_array().unwrap();
                assert!(messages.iter().any(|message| {
                    message["content"].as_array().is_some_and(|parts| parts.iter().any(|part| {
                        part["image_url"]["url"].as_str().is_some_and(|url| {
                            url.starts_with("data:image/jpeg;base64,")
                        })
                    }))
                }), "{body}");
                send_answer(&mut stream, Protocol::Chat);
                continue;
            }
            let path = if index == 0 { "page" } else { "wait" };
            let (name, arguments) = if index == 1 {
                ("browser_screenshot", "{}".into())
            } else {
                ("browser_navigate", json!({"url":format!("https://example.com/{path}")}).to_string())
            };
            send_event(&mut stream, json!({"choices":[{"delta":{"tool_calls":[{"index":0,
                "id":format!("browse-{index}"),"type":"function",
                "function":{"name":name,"arguments":arguments}
            }]},"finish_reason":"tool_calls"}]}));
            write!(stream, "data: [DONE]\n\n").unwrap();
        }
    });
    let browser = Arc::new(Browser {
        calls: Mutex::default(),
        opened: tokio::sync::Notify::new(),
        closed: Mutex::default(),
    });
    let runtime = Runtime::new(home.path().join("agent"), None).with_browser(browser.clone());
    let session = dispatch(&runtime, "session/start", json!({
        "approvalPolicy":"always","model":{"model":"fixture","baseUrl":base_url,"capabilities":{"vision":"supported"}}
    })).response.unwrap()["result"]["sessionId"].as_str().unwrap().to_owned();
    let start = |text: &str| dispatch(&runtime, "turn/start", json!({"sessionId":session,"text":text})).pending.unwrap();
    let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
    let notify: Arc<dyn Fn(Value) + Send + Sync> = Arc::new(move |event| { let _ = sender.send(event); });
    let first = tokio::spawn(start("read a public page").run(notify.clone()));
    let approval = wait_event(&mut events, "approval/request").await;
    assert!(browser.calls.lock().unwrap().is_empty());
    let approve = |id: &Value| {
        assert_eq!(dispatch(&runtime, "approval/respond", json!({"id":id,"approved":true}))
            .response.unwrap()["result"]["accepted"], true);
    };
    approve(&approval["id"]);
    tokio::time::timeout(Duration::from_secs(5), first).await.unwrap().unwrap();
    let history = dispatch(&runtime, "session/history", json!({"sessionId":session}))
        .response.unwrap();
    let capture = history["result"]["items"].as_array().unwrap().iter()
        .find(|item| item["toolName"] == "browser_screenshot").unwrap();
    assert_eq!(capture["content"][0]["hint"], "浏览器截图");
    assert!(capture["content"][0]["url"].as_str().unwrap().starts_with("data:image/jpeg;base64,"));
    browser.opened.notified().await;
    assert_eq!(*browser.calls.lock().unwrap(), [format!("{session} https://example.com/page")]);

    let second = tokio::spawn(start("open a delayed page").run(notify));
    let approval = wait_event(&mut events, "approval/request").await;
    approve(&approval["id"]);
    tokio::time::timeout(Duration::from_secs(5), browser.opened.notified()).await.unwrap();
    assert_eq!(dispatch(&runtime, "turn/interrupt", json!({
        "sessionId":session,"turnId":approval["params"]["turnId"]
    })).response.unwrap()["result"]["interrupted"], true);
    tokio::time::timeout(Duration::from_secs(5), second).await.unwrap().unwrap();
    assert_eq!(*browser.closed.lock().unwrap(), [session]);
    model.join().unwrap();
}

#[tokio::test]
async fn desktop_computer_observation_requires_enabled_plugin_and_live_approval() {
    use aiclaw_app_server::computer::{
        Action, Capture, ComputerHost, ElementOperation, Observation, WindowInput, WindowQuery,
    };
    use image::{ImageEncoder, codecs::png::PngEncoder};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Desktop(AtomicUsize, AtomicUsize, AtomicUsize, AtomicUsize);
    impl ComputerHost for Desktop {
        fn supports_capture(&self) -> bool {
            true
        }

        fn capture<'a>(&'a self, target: &'a WindowQuery) -> Capture<'a> {
            Box::pin(async move {
                assert_eq!((target.pid, target.window_id), (123, 456));
                assert!(!target.include_accessibility_tree && target.include_screenshot);
                self.1.fetch_add(1, Ordering::Relaxed);
                let mut png = Vec::new();
                PngEncoder::new(&mut png)
                    .write_image(
                        &[30, 180, 70].repeat(12),
                        4,
                        3,
                        image::ExtendedColorType::Rgb8,
                    )
                    .unwrap();
                Ok(png)
            })
        }

        fn supports_elements(&self) -> bool {
            true
        }

        fn supports_window_input(&self) -> bool {
            true
        }

        fn observe_in<'a>(&'a self, session: &'a str, action: Action) -> Observation<'a> {
            match action {
                Action::Element(target, ElementOperation::SetValue(value)) => {
                    Box::pin(async move {
                        assert!(!session.is_empty());
                        assert_eq!((target.pid, target.window_id), (123, 456));
                        assert_eq!(target.token, format!("{}:1", "a".repeat(32)));
                        assert_eq!(value, "approved replacement");
                        self.2.fetch_add(1, Ordering::Relaxed);
                        Ok(json!({"verified":true}))
                    })
                }
                Action::Input(target, WindowInput::Click { point, count, right }) => {
                    Box::pin(async move {
                        assert_eq!((target.pid, target.window_id), (123, 456));
                        assert_eq!((point.x,point.y), (10.0,20.0));
                        assert_eq!(count, 1);
                        assert!(!right);
                        self.3.fetch_add(1, Ordering::Relaxed);
                        Ok(json!({"dispatched":true,"verified":false}))
                    })
                }
                action => self.observe(action),
            }
        }

        fn observe<'a>(&'a self, action: Action) -> Observation<'a> {
            Box::pin(async move {
                let Action::WindowState(target) = action else {
                    panic!("unexpected computer request");
                };
                assert_eq!((target.pid, target.window_id), (123, 456));
                assert_eq!(target.query.as_deref(), Some("fixture"));
                self.0.fetch_add(1, Ordering::Relaxed);
                Ok(json!({"elements":[{"role":"AXStaticText","value":"Fixture document"}]}))
            })
        }
    }

    let home = tempfile::tempdir().unwrap();
    let database = home.path().join("app.db");
    let host = Arc::new(Desktop(
        AtomicUsize::new(0),
        AtomicUsize::new(0),
        AtomicUsize::new(0),
        AtomicUsize::new(0),
    ));
    let runtime = Runtime::new(home.path().join("agent"), Some(database.clone()))
        .with_desktop_mail()
        .with_computer(host.clone());
    let list = || {
        dispatch(&runtime, "plugin/list", json!({}))
            .response
            .unwrap()["result"]["plugins"]
            .as_array()
            .unwrap()
            .iter()
            .find(|plugin| plugin["pluginId"] == "aiclaw.computer-use")
            .unwrap()
            .clone()
    };
    let toggle = |uuid: &Value, enabled| {
        assert_eq!(
            dispatch(
                &runtime,
                "plugin/toggle",
                json!({"uuid":uuid,"enabled":enabled})
            )
            .response
            .unwrap()["result"]["ok"],
            true
        );
    };
    let plugin = list();
    assert_eq!(plugin["enabled"], false);
    toggle(&plugin["uuid"], true);

    // Old databases may use a different record UUID. Keep the original row identity.
    let db = rusqlite::Connection::open(&database).unwrap();
    db.execute(
        "UPDATE plugins SET uuid='saved-computer-id' WHERE plugin_id='aiclaw.computer-use'",
        [],
    )
    .unwrap();
    drop(db);
    assert_eq!(list()["uuid"], "saved-computer-id");
    assert_eq!(list()["enabled"], true);

    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}/v1", server.local_addr().unwrap());
    let model = thread::spawn(move || {
        for index in 0..12 {
            let (mut stream, _) = server.accept().unwrap();
            let body = request_body(&stream);
            for tool_name in [
                "computer_list_windows",
                "computer_get_window_state",
                "computer_click",
                "computer_set_value",
                "computer_hotkey",
                "computer_scroll",
                "computer_drag",
                "computer_type_text",
            ] {
                assert!(
                    body["tools"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|tool| tool["function"]["name"] == tool_name)
                );
            }
            start_sse(&mut stream);
            if index % 2 == 1 {
                let tools = body["messages"].as_array().unwrap();
                if index == 3 {
                    assert!(body.to_string().contains("Fixture document"));
                }
                if index == 5 {
                    assert!(tools.iter().any(|message| {
                        message["content"].as_array().is_some_and(|parts| {
                            parts.iter().any(|part| {
                                part["image_url"]["url"]
                                    .as_str()
                                    .is_some_and(|url| url.starts_with("data:image/jpeg;base64,"))
                            })
                        })
                    }));
                }
                if index == 7 {
                    assert!(body.to_string().contains("verified"));
                }
                if index == 9 {
                    assert!(body.to_string().contains("用户拒绝操作电脑窗口"));
                }
                if index == 11 {
                    assert!(tools.last().unwrap()["content"].as_str().unwrap().contains("dispatched"));
                }
                send_answer(&mut stream, Protocol::Chat);
            } else {
                let (name, arguments) = match index {
                    0 => ("computer_list_windows", json!({"app":"Fixture","pid":123})),
                    2 => (
                        "computer_get_window_state",
                        json!({"pid":123,"window_id":456,"query":"fixture"}),
                    ),
                    4 => (
                        "computer_get_window_state",
                        json!({"pid":123,"window_id":456,
                        "include_screenshot":true,"include_accessibility_tree":false}),
                    ),
                    6 => (
                        "computer_set_value",
                        json!({"pid":123,"window_id":456,
                        "element_token":format!("{}:1", "a".repeat(32)),"value":"approved replacement"}),
                    ),
                    _ => ("computer_click", json!({"pid":123,"window_id":456,"x":10,"y":20})),
                };
                send_event(
                    &mut stream,
                    json!({"choices":[{"delta":{"tool_calls":[{"index":0,
                    "id":format!("computer-{index}"),"type":"function",
                    "function":{"name":name,"arguments":arguments.to_string()}
                }]},"finish_reason":"tool_calls"}]}),
                );
                write!(stream, "data: [DONE]\n\n").unwrap();
            }
        }
    });
    let session = dispatch(
        &runtime,
        "session/start",
        json!({
            "approvalPolicy":"bypass","model":{"model":"fixture","baseUrl":base_url,"capabilities":{"vision":"supported"}}
        }),
    )
    .response
    .unwrap()["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
    let notify: Arc<dyn Fn(Value) + Send + Sync> = Arc::new(move |event| {
        let _ = sender.send(event);
    });

    for (sequence, approved) in [false, true, true, true, false, true].into_iter().enumerate() {
        let turn = dispatch(
            &runtime,
            "turn/start",
            json!({"sessionId":session,"text":format!("查看窗口 {sequence}")}),
        )
        .pending
        .unwrap();
        let pending = tokio::spawn(turn.run(notify.clone()));
        let approval = tokio::time::timeout(
            Duration::from_secs(5),
            wait_event(&mut events, "approval/request"),
        )
        .await
        .unwrap();
        assert_eq!(host.0.load(Ordering::Relaxed), usize::from(sequence >= 2));
        assert_eq!(host.1.load(Ordering::Relaxed), usize::from(sequence >= 3));
        assert_eq!(host.2.load(Ordering::Relaxed), usize::from(sequence >= 4));
        assert_eq!(host.3.load(Ordering::Relaxed), 0);
        if sequence >= 4 {
            assert!(approval["params"]["detail"].as_str().unwrap().contains("(10, 20)"));
        }
        if sequence == 3 {
            assert!(
                approval["params"]["detail"]
                    .as_str()
                    .unwrap()
                    .contains("approved replacement")
            );
        }
        assert_eq!(
            dispatch(
                &runtime,
                "approval/respond",
                json!({"id":approval["id"],"approved":approved})
            )
            .response
            .unwrap()["result"]["accepted"],
            true
        );
        tokio::time::timeout(Duration::from_secs(5), pending)
            .await
            .unwrap()
            .unwrap();
    }
    assert_eq!(host.0.load(Ordering::Relaxed), 1);
    assert_eq!(host.1.load(Ordering::Relaxed), 1);
    assert_eq!(host.2.load(Ordering::Relaxed), 1);
    assert_eq!(host.3.load(Ordering::Relaxed), 1);
    let history = dispatch(&runtime, "session/history", json!({"sessionId":session}))
        .response
        .unwrap();
    assert!(
        history["result"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| {
                item["toolName"] == "computer_get_window_state"
                    && item["content"][0]["hint"] == "桌面窗口截图"
            })
    );
    toggle(&list()["uuid"], false);
    assert_eq!(list()["enabled"], false);
    model.join().unwrap();
}

#[tokio::test]
async fn desktop_stop_only_interrupts_active_computer_tools() {
    use aiclaw_app_server::computer::{Action, ComputerHost, Observation};
    use std::sync::atomic::{AtomicBool, Ordering};

    struct Desktop {
        entered: tokio::sync::Notify,
        dropped: AtomicBool,
    }
    struct Active<'a>(&'a AtomicBool);
    impl Drop for Active<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }
    impl ComputerHost for Desktop {
        fn observe<'a>(&'a self, _action: Action) -> Observation<'a> {
            Box::pin(async move {
                let _active = Active(&self.dropped);
                self.entered.notify_one();
                std::future::pending().await
            })
        }
    }

    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", server.local_addr().unwrap());
    let (normal_started, normal_seen) = tokio::sync::oneshot::channel();
    let (finish_normal, wait_normal) = std::sync::mpsc::channel();
    let model = thread::spawn(move || {
        let (mut normal, _) = server.accept().unwrap();
        assert!(
            request_body(&normal)
                .to_string()
                .contains("ordinary active request")
        );
        normal_started.send(()).unwrap();
        let normal = thread::spawn(move || {
            wait_normal.recv_timeout(Duration::from_secs(10)).unwrap();
            start_sse(&mut normal);
            send_answer(&mut normal, Protocol::Chat);
        });
        for index in 0..2 {
            let (mut computer, _) = server.accept().unwrap();
            assert!(
                request_body(&computer)
                    .to_string()
                    .contains("computer_list_windows")
            );
            start_sse(&mut computer);
            let (name, arguments) = if index == 0 {
                ("computer_list_windows", "{}")
            } else {
                ("computer_get_window_state", r#"{"pid":1876,"window_id":12}"#)
            };
            send_event(
                &mut computer,
                json!({"choices":[{"delta":{"tool_calls":[{
                "index":0,"id":format!("window-{index}"),"type":"function",
                "function":{"name":name,"arguments":arguments}
            }]},"finish_reason":"tool_calls"}]}),
            );
            write!(computer, "data: [DONE]\n\n").unwrap();
        }
        normal.join().unwrap();
    });

    let home = tempfile::tempdir().unwrap();
    let host = Arc::new(Desktop {
        entered: tokio::sync::Notify::new(),
        dropped: AtomicBool::new(false),
    });
    let runtime = Runtime::new(home.path().join("agent"), Some(home.path().join("app.db")))
        .with_desktop_mail()
        .with_computer(host.clone());
    let plugins = dispatch(&runtime, "plugin/list", json!({}))
        .response
        .unwrap();
    let plugin = plugins["result"]["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["pluginId"] == "aiclaw.computer-use")
        .unwrap();
    assert_eq!(
        dispatch(
            &runtime,
            "plugin/toggle",
            json!({"uuid":plugin["uuid"],"enabled":true})
        )
        .response
        .unwrap()["result"]["ok"],
        true
    );
    let new_session = || {
        dispatch(
            &runtime,
            "session/start",
            json!({"model":{"model":"fixture","baseUrl":base}}),
        )
        .response
        .unwrap()["result"]["sessionId"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let normal_id = new_session();
    let computer_id = new_session();
    let start = |session: &str, text: &str| {
        dispatch(
            &runtime,
            "turn/start",
            json!({"sessionId":session,"text":text}),
        )
        .pending
        .unwrap()
    };
    let (events, mut computer_events) = tokio::sync::mpsc::unbounded_channel();
    let relay = Arc::new(move |event| {
        let _ = events.send(event);
    });
    let normal = tokio::spawn(start(&normal_id, "ordinary active request").run(Arc::new(|_| {})));
    tokio::time::timeout(Duration::from_secs(5), normal_seen)
        .await
        .unwrap()
        .unwrap();
    assert!(runtime.interrupt_computer().is_empty());

    for approve in [false, true] {
        let turn = tokio::spawn(start(&computer_id, "List desktop windows").run(relay.clone()));
        let active = wait_event(&mut computer_events, "computer/status").await;
        assert_eq!(active["params"]["active"]["sessionId"], computer_id);
        assert_eq!(active["params"]["mode"], "ready");
        assert_eq!(active["params"]["active"]["phase"], "awaitingApproval");
        let approval = tokio::time::timeout(
            Duration::from_secs(5),
            wait_event(&mut computer_events, "approval/request"),
        )
        .await
        .unwrap();
        if approve {
            assert_eq!(active["params"]["active"]["pid"], 1876);
            assert_eq!(active["params"]["active"]["windowId"], 12);
            assert_eq!(
                dispatch(
                    &runtime,
                    "approval/respond",
                    json!({"id":approval["id"],"approved":true})
                )
                .response
                .unwrap()["result"]["accepted"],
                true
            );
            tokio::time::timeout(Duration::from_secs(5), host.entered.notified())
                .await
                .unwrap();
            let observing = wait_event(&mut computer_events, "computer/status").await;
            assert_eq!(observing["params"]["active"]["phase"], "observing");
            assert_eq!(observing["params"]["active"]["windowId"], 12);
        }
        let action = if approve { "stop" } else { "pause" };
        let mode = if approve { "stopped" } else { "paused" };
        assert_eq!(
            runtime.control_computer(action).unwrap(),
            [computer_id.clone()]
        );
        assert_eq!(runtime.computer_status()["mode"], mode);
        tokio::time::timeout(Duration::from_secs(5), turn)
            .await
            .unwrap()
            .unwrap();
        let finished = wait_event(&mut computer_events, "computer/status").await;
        assert!(finished["params"]["active"].is_null());
        assert_eq!(finished["params"]["mode"], mode);
        assert_eq!(host.dropped.load(Ordering::Acquire), approve);
        assert!(!normal.is_finished());
        assert!(runtime.interrupt_computer().is_empty());
        assert!(runtime.control_computer("resume").unwrap().is_empty());
        assert_eq!(runtime.computer_status()["mode"], "ready");
    }

    finish_normal.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), normal)
        .await
        .unwrap()
        .unwrap();
    model.join().unwrap();
}

#[tokio::test]
async fn steering_during_compaction_reaches_next_request_before_queued_input() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = Runtime::new(temp.path().to_owned(), None);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let (started, compacting) = tokio::sync::oneshot::channel();
    let (done, received) = mpsc::channel();
    let fixture = thread::spawn(move || {
        let (mut first, _) = listener.accept().unwrap();
        request_body(&first);
        context_reply(&mut first, &"long project history ".repeat(3000), 126);

        let (mut blocked, _) = listener.accept().unwrap();
        assert!(
            request_body(&blocked)["messages"]
                .to_string()
                .contains("Write a concise handoff")
        );
        start_sse(&mut blocked);
        started.send(()).unwrap();
        // A cancelled SSE connection may close via FIN or RST on macOS.
        match blocked.read(&mut [0]) {
            Ok(0) => {}
            Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {}
            other => panic!("expected interrupted stream, got {other:?}"),
        }

        let (mut retry, _) = listener.accept().unwrap();
        assert!(
            request_body(&retry)["messages"]
                .to_string()
                .contains("Write a concise handoff")
        );
        context_reply(&mut retry, "Verified handoff", 125);
        for expected in ["priority-input", "waiting-input"] {
            let (mut stream, _) = listener.accept().unwrap();
            let body = request_body(&stream);
            let messages = body["messages"].as_array().unwrap();
            assert!(body["tools"].is_array());
            assert!(
                messages.last().unwrap()["content"]
                    .as_str()
                    .unwrap()
                    .ends_with(&format!("\n\n{expected}"))
            );
            assert_eq!(
                body["messages"]
                    .to_string()
                    .matches("priority-input")
                    .count(),
                1
            );
            context_reply(&mut stream, "done", 200);
        }
        done.send(()).unwrap();
    });
    let start = dispatch(
        &runtime,
        "session/start",
        json!({"model":{
            "model":"fixture","baseUrl":base,"contextWindow":12000
        }}),
    )
    .response
    .unwrap();
    let session = &start["result"]["sessionId"];
    assert!(
        run_context_turn(&runtime, session.as_str().unwrap(), "seed").await["params"]["error"]
            .is_null()
    );
    let submit = |id: &str| {
        dispatch(
            &runtime,
            "turn/start",
            json!({
                "sessionId":session,"requestId":id,"text":id,"mode":"queue"
            }),
        )
    };
    let task = tokio::spawn(submit("original").pending.unwrap().run(Arc::new(|_| {})));
    tokio::time::timeout(Duration::from_secs(8), compacting)
        .await
        .unwrap()
        .unwrap();
    for id in ["waiting-input", "priority-input"] {
        assert_eq!(submit(id).response.unwrap()["result"]["queued"], true);
    }
    let steer = dispatch(
        &runtime,
        "session/recover",
        json!({
            "sessionId":session,"requestId":"priority-input","action":"steer"
        }),
    )
    .response
    .unwrap();
    assert_eq!(steer["result"]["queued"], true);
    tokio::time::timeout(Duration::from_secs(8), task)
        .await
        .unwrap()
        .unwrap();
    let status = dispatch(&runtime, "session/context", json!({"sessionId":session}))
        .response
        .unwrap();
    assert_eq!(status["result"]["compactions"], 1);
    received.recv_timeout(Duration::from_secs(5)).unwrap();
    fixture.join().unwrap();
}

#[tokio::test]
async fn queue_recovery_after_restart_preserves_edits_and_never_replays_completed_input() {
    let temp = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let runtime = Runtime::new(temp.path().to_owned(), None);
    let start = dispatch(
        &runtime,
        "session/start",
        json!({"model":{"model":"fixture","baseUrl":base}}),
    )
    .response
    .unwrap();
    let session = &start["result"]["sessionId"];
    let submit = |id: &str| {
        dispatch(
            &runtime,
            "turn/start",
            json!({
                "sessionId":session,"requestId":id,"text":id,"mode":"queue"
            }),
        )
    };
    // Simulate process loss after admission but before the worker starts.
    let active = submit("interrupted").pending.unwrap();
    for id in ["one", "two"] {
        assert_eq!(submit(id).response.unwrap()["result"]["queued"], true);
    }
    let edit = dispatch(
        &runtime,
        "session/queueEdit",
        json!({
            "sessionId":session,"requestId":"one","text":"edited-one","expectedText":"one"
        }),
    )
    .response
    .unwrap();
    assert_eq!(edit["result"]["edited"], true);
    // Snapshot before PendingTurn::drop can mark the running submission abandoned.
    let recovered = tempfile::tempdir().unwrap();
    rusqlite::Connection::open(temp.path().join("sessions.db"))
        .unwrap()
        .execute(
            "VACUUM INTO ?1",
            [recovered.path().join("sessions.db").to_str().unwrap()],
        )
        .unwrap();
    drop(active);
    drop(runtime);

    let (done, received) = mpsc::channel();
    let fixture = thread::spawn(move || {
        for expected in ["edited-one", "two"] {
            let (mut stream, _) = listener.accept().unwrap();
            let body = request_body(&stream);
            assert!(
                body["messages"].as_array().unwrap().last().unwrap()["content"]
                    .as_str()
                    .unwrap()
                    .ends_with(&format!("\n\n{expected}"))
            );
            context_reply(&mut stream, "done", 100);
        }
        done.send(()).unwrap();
    });
    let work = |rt: &Runtime| {
        dispatch(rt, "session/work", json!({"sessionId":session}))
            .response
            .unwrap()["result"]["pending"]
            .clone()
    };
    let recover = |rt: &Runtime, id: &str, action: &str| {
        dispatch(
            rt,
            "session/recover",
            json!({
                "sessionId":session,"requestId":id,"action":action
            }),
        )
    };
    for (index, id) in ["one", "two"].into_iter().enumerate() {
        let rt = Runtime::new(recovered.path().to_owned(), None);
        if index == 0 {
            assert_eq!(work(&rt)[0]["state"], "uncertain");
            assert!(recover(&rt, id, "resume").response.unwrap()["error"].is_object());
            assert_eq!(
                recover(&rt, "interrupted", "dismiss").response.unwrap()["result"]["dismissed"],
                true
            );
        }
        let pending = work(&rt);
        assert_eq!(pending.as_array().unwrap().len(), 2 - index);
        assert_eq!(pending[0]["requestId"], id);
        let job = recover(&rt, id, "resume").pending.unwrap();
        tokio::time::timeout(Duration::from_secs(8), job.run(Arc::new(|_| {})))
            .await
            .unwrap();
        assert!(recover(&rt, id, "resume").response.unwrap()["error"].is_object());
    }
    let rt = Runtime::new(recovered.path().to_owned(), None);
    assert_eq!(work(&rt), json!([]));
    let history = dispatch(&rt, "session/history", json!({"sessionId":session}))
        .response
        .unwrap();
    let texts: Vec<_> = history["result"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["kind"] == "userMessage")
        .map(|item| &item["text"])
        .collect();
    // Admission already persisted the interrupted user message. Dismissal keeps its history.
    assert_eq!(texts, ["interrupted", "edited-one", "two"]);
    received.recv_timeout(Duration::from_secs(5)).unwrap();
    fixture.join().unwrap();
}

#[tokio::test]
async fn desktop_computer_freefall_gates_screen_and_action_even_in_bypass() {
    use aiclaw_app_server::computer::{Action, ComputerHost, Observation};
    use base64::{Engine, engine::general_purpose::STANDARD};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Fixture(AtomicUsize);
    impl ComputerHost for Fixture {
        fn is_freefall(&self) -> bool {
            true
        }

        fn observe(&self, action: Action) -> Observation<'_> {
            Box::pin(async move {
                assert!(matches!(action, Action::FreefallObserve(_)));
                self.0.fetch_add(1, Ordering::Relaxed);
                let mut bytes = Vec::new();
                image::codecs::jpeg::JpegEncoder::new(&mut bytes)
                    .encode_image(&image::RgbImage::new(16, 16))
                    .unwrap();
                Ok(json!({"app":"FixtureApp","frame_id":"00000000-0000-4000-8000-000000000001",
                    "mode":"background","jpeg":STANDARD.encode(bytes)}))
            })
        }
    }

    let home = tempfile::tempdir().unwrap();
    let host = Arc::new(Fixture(AtomicUsize::new(0)));
    let runtime = Runtime::new(home.path().join("agent"), Some(home.path().join("app.db")))
        .with_desktop_mail()
        .with_computer(host.clone());
    let list = dispatch(&runtime, "plugin/list", json!({}))
        .response
        .unwrap();
    let plugin = list["result"]["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "Freefall")
        .unwrap();
    assert_eq!(plugin["enabled"], true);

    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}/v1", server.local_addr().unwrap());
    let model = thread::spawn(move || {
        for index in 0..3 {
            let (mut stream, _) = server.accept().unwrap();
            let body = request_body(&stream);
            let names: Vec<_> = body["tools"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|t| t["function"]["name"].as_str())
                .filter(|n| n.starts_with("computer_"))
                .collect();
            assert_eq!(names, ["computer_observe", "computer_act"]);
            start_sse(&mut stream);
            if index == 2 {
                assert!(body.to_string().contains("用户拒绝操作电脑窗口"));
                send_answer(&mut stream, Protocol::Chat);
                break;
            }
            let (name, args) = if index == 0 {
                ("computer_observe", json!({"app":"FixtureApp"}))
            } else {
                assert!(body.to_string().contains("data:image/jpeg;base64,"));
                assert!(
                    body.to_string()
                        .contains("00000000-0000-4000-8000-000000000001")
                );
                (
                    "computer_act",
                    json!({"app":"FixtureApp","frame_id":"00000000-0000-4000-8000-000000000001","line":"click 1 1"}),
                )
            };
            send_event(
                &mut stream,
                json!({"choices":[{"delta":{"tool_calls":[{"index":0,
                "id":format!("freefall-{index}"),"type":"function",
                "function":{"name":name,"arguments":args.to_string()}}]},"finish_reason":"tool_calls"}]}),
            );
            write!(stream, "data: [DONE]\n\n").unwrap();
        }
    });
    let start = dispatch(&runtime, "session/start", json!({
        "approvalPolicy":"bypass","model":{"model":"fixture","baseUrl":base_url,"capabilities":{"vision":"supported"}}
    })).response.unwrap();
    let turn = dispatch(
        &runtime,
        "turn/start",
        json!({"sessionId":start["result"]["sessionId"],"text":"操作共享画面"}),
    )
    .pending
    .unwrap();
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    let pending = tokio::spawn(turn.run(Arc::new(move |event| {
        let _ = tx.send(event);
    })));
    for (approved, detail) in [(true, "FixtureApp"), (false, "click 1 1")] {
        let request = tokio::time::timeout(
            Duration::from_secs(5),
            wait_event(&mut events, "approval/request"),
        )
        .await
        .unwrap();
        assert!(
            request["params"]["detail"]
                .as_str()
                .unwrap()
                .contains(detail)
        );
        assert_eq!(host.0.load(Ordering::Relaxed), usize::from(!approved));
        let response = dispatch(
            &runtime,
            "approval/respond",
            json!({"id":request["id"],"approved":approved}),
        );
        assert_eq!(response.response.unwrap()["result"]["accepted"], true);
    }
    tokio::time::timeout(Duration::from_secs(5), pending)
        .await
        .unwrap()
        .unwrap();
    model.join().unwrap();
    assert_eq!(host.0.load(Ordering::Relaxed), 1);
}

#[path = "tool_turn/desktop_task.rs"]
mod desktop_task;

#[path = "tool_turn/continuity.rs"]
mod continuity;
