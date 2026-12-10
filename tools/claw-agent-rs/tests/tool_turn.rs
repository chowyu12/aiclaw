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
    run_tool_turn(false).await;
}

#[tokio::test]
async fn responses_executes_and_replays_tools_with_scoped_reasoning() {
    run_tool_turn(true).await;
}

async fn run_tool_turn(responses: bool) {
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
        for index in 0..3 {
            let (mut stream, _) = listener.accept().unwrap();
            let body = request_body(&stream);
            bodies_tx.send(body).unwrap();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            if index == 0 {
                send_tool_calls(&mut stream, responses);
            } else if responses {
                send_event(
                    &mut stream,
                    json!({"type":"response.completed","response":{"status":"completed",
                    "output":[{"type":"message","content":[{"type":"output_text","text":"verified answer"}]}]}}),
                );
            } else {
                send_event(
                    &mut stream,
                    json!({"choices":[{"delta":{"content":"verified answer"},"finish_reason":"stop"}]}),
                );
                write!(stream, "data: [DONE]\n\n").unwrap();
            }
        }
    });
    let runtime = Runtime::new(home.clone(), None);
    let protocol = if responses {
        "responses"
    } else {
        "chat-completions"
    };
    let session = dispatch(&runtime, "session/start", json!({
        "workdir":workspace, "model":{"model":"fixture","baseUrl":base_url,"apiProtocol":protocol}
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
        assert_eq!(
            if responses {
                &tool["name"]
            } else {
                &tool["function"]["name"]
            },
            name
        );
    }
    let follow = bodies_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let elements = if responses {
        &follow["input"]
    } else {
        &follow["messages"]
    };
    assert_tool_outputs(elements, responses);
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
    }

    let reopened = Runtime::new(home, None);
    let follow = dispatch(
        &reopened,
        "turn/start",
        json!({"sessionId":session,"text":"Follow up"}),
    );
    assert!(follow.response.unwrap()["error"].is_null());
    tokio::time::timeout(Duration::from_secs(5), follow.pending.unwrap().run(record))
        .await
        .unwrap();
    let body = bodies_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_tool_outputs(
        if responses {
            &body["input"]
        } else {
            &body["messages"]
        },
        responses,
    );
    fixture.join().unwrap();
}

fn assert_tool_outputs(elements: &Value, responses: bool) {
    let elements = elements.as_array().unwrap();
    let results: Vec<_> = if responses {
        assert!(
            elements
                .iter()
                .any(|item| item["type"] == "reasoning" && item["encrypted_content"] == "opaque")
        );
        elements
            .iter()
            .filter(|item| item["type"] == "function_call_output")
            .map(|item| item["output"].as_str().unwrap())
            .collect()
    } else {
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

fn send_tool_calls(stream: &mut TcpStream, responses: bool) {
    let mut calls = vec![
        ("current_time", "{}"),
        ("list_dir", "{}"),
        ("read_file", r#"{"path":"note.txt","offset":2,"limit":1}"#),
        ("read_file", r#"{"path":"internal-state/private.txt"}"#),
    ];
    if cfg!(unix) {
        calls.push(("read_file", r#"{"path":"alias.txt"}"#));
    }
    if responses {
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
    } else {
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
}
