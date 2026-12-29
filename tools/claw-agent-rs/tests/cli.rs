use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::Path,
    process::{Command, Output, Stdio},
    thread,
    time::Duration,
};

fn command(profile: &Path, workspace: &Path, endpoint: &str, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_aiclaw"));
    command
        .args(args)
        .arg("--data-home")
        .arg(profile)
        .current_dir(workspace)
        .env("AICLAW_LLM_KEY", "fixture-credential")
        .env("AICLAW_MODEL", "fixture")
        .env("AICLAW_BASE_URL", endpoint)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

fn success(output: Output) -> String {
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

fn events(output: &Output) -> Vec<Value> {
    std::str::from_utf8(&output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn request(socket: &TcpStream) -> Value {
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut input = BufReader::new(socket);
    let mut length = None;
    loop {
        let mut line = String::new();
        assert_ne!(input.read_line(&mut line).unwrap(), 0);
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = Some(value.trim().parse::<usize>().unwrap());
        }
        if line == "\r\n" {
            break;
        }
    }
    let mut bytes = vec![0; length.unwrap()];
    input.read_exact(&mut bytes).unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

fn sse(socket: &mut TcpStream, event: Value) {
    write!(socket, "data: {event}\n\n").unwrap();
}

fn reply(socket: &mut TcpStream, text: &str) {
    start_sse(socket);
    sse(
        socket,
        json!({"choices":[{"delta":{"content":text},"finish_reason":"stop"}]}),
    );
    sse(
        socket,
        json!({"usage":{"prompt_tokens":15,"completion_tokens":5}}),
    );
    socket.write_all(b"data: [DONE]\n\n").unwrap();
}

fn start_sse(socket: &mut TcpStream) {
    socket
        .write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
        )
        .unwrap();
}

#[test]
fn cli_streams_jsonl_and_resumes_saved_sessions_by_id_and_workspace() {
    let temp = tempfile::tempdir().unwrap();
    let profile = temp.path().join("cli");
    let workspace = temp.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        for (index, (prompt, answer)) in [
            ("first prompt", "first response"),
            ("second prompt", "second response"),
            ("third prompt", "third response"),
        ]
        .into_iter()
        .enumerate()
        {
            let (mut socket, _) = listener.accept().unwrap();
            let body = request(&socket);
            assert!(body["messages"].to_string().contains(prompt));
            if index > 0 {
                assert!(body["messages"].to_string().contains("first response"));
            }
            reply(&mut socket, answer);
        }
    });
    let mut child = command(&profile, &workspace, &endpoint, &["exec", "--json", "-"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"first prompt\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let first = events(&output);
    let id = first[0]["session_id"].as_str().unwrap();
    assert_eq!(first[0]["type"], "session.started");
    assert!(
        first
            .iter()
            .any(|event| event["type"] == "message.delta" && event["delta"] == "first response")
    );
    assert_eq!(first.last().unwrap()["usage"]["totalTokens"], 20);

    let explicit = command(
        &profile,
        &workspace,
        &endpoint,
        &["exec", "resume", id, "--json", "second prompt"],
    )
    .output()
    .unwrap();
    assert!(explicit.status.success(), "{explicit:?}");
    assert_eq!(events(&explicit)[0]["session_id"], id);
    let latest = command(
        &profile,
        &workspace,
        &endpoint,
        &["exec", "resume", "--last", "--json", "third prompt"],
    )
    .output()
    .unwrap();
    assert!(latest.status.success(), "{latest:?}");
    assert_eq!(events(&latest)[0]["session_id"], id);
    server.join().unwrap();

    let listing = success(
        command(&profile, &workspace, &endpoint, &["sessions", "list"])
            .output()
            .unwrap(),
    );
    assert_eq!(listing.lines().count(), 1);
    assert!(listing.contains(id));
    let result = success(
        command(
            &profile,
            &workspace,
            &endpoint,
            &["sessions", "search", "first", "--open"],
        )
        .output()
        .unwrap(),
    );
    assert!(result.contains("You: first prompt"));
    assert!(result.contains("AIClaw: third response"));
    let open = success(
        command(
            &profile,
            &workspace,
            &endpoint,
            &["sessions", "open", &format!("aiclaw://sessions/{id}")],
        )
        .output()
        .unwrap(),
    );
    assert_eq!(open, result);
}

#[test]
fn cli_manages_saved_providers_without_printing_api_keys() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path();
    let profile = workspace.join("cli");
    let endpoint = "http://127.0.0.1:9999/v1";
    let provider = success(
        command(
            &profile,
            workspace,
            endpoint,
            &[
                "providers",
                "add",
                "local fixture",
                "--base-url",
                endpoint,
                "--models",
                "fixture",
            ],
        )
        .output()
        .unwrap(),
    );
    let id = provider.split('\t').next().unwrap();
    assert!(id.parse::<i64>().unwrap() > 0);
    let listed = success(
        command(&profile, workspace, endpoint, &["providers", "list"])
            .output()
            .unwrap(),
    );
    assert!(listed.contains("local fixture"));
    assert!(listed.contains("key_set=true"));
    assert!(!listed.contains("fixture-credential"));
    let models = success(
        command(&profile, workspace, endpoint, &["models", "list"])
            .output()
            .unwrap(),
    );
    assert_eq!(models.trim(), format!("{id}\tfixture"));
    std::fs::write(
        profile.join("config.json"),
        br#"{"mcpServers":{},"original":true}"#,
    )
    .unwrap();
    success(
        command(
            &profile,
            workspace,
            endpoint,
            &["models", "use", "--provider", id, "--model", "fixture"],
        )
        .output()
        .unwrap(),
    );
    let saved: Value =
        serde_json::from_slice(&std::fs::read(profile.join("config.json")).unwrap()).unwrap();
    assert_eq!(saved["original"], true);
    let output = success(
        command(&profile, workspace, endpoint, &["config", "show"])
            .output()
            .unwrap(),
    );
    let summary: Value = serde_json::from_str(&output).unwrap();
    assert_eq!(summary["provider_id"], id.parse::<i64>().unwrap());
    assert_eq!(summary["model"], "fixture");
}

#[test]
fn cli_exec_rejects_unattended_writes_and_interactive_run_can_confirm() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let profile = temp.path().join("cli");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        for _ in 0..2 {
            let (mut socket, _) = listener.accept().unwrap();
            let _ = request(&socket);
            start_sse(&mut socket);
            sse(
                &mut socket,
                json!({"choices":[{"delta":{"tool_calls":[{
                    "index":0,"id":"write","type":"function","function":{
                        "name":"write_file","arguments":json!({"path":"proof.txt","content":"allowed"}).to_string()
                    }
                }]}}]}),
            );
            sse(
                &mut socket,
                json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
            );
            socket.write_all(b"data: [DONE]\n\n").unwrap();
        }
        let (mut continued, _) = listener.accept().unwrap();
        let body = request(&continued);
        assert_eq!(
            body["messages"].as_array().unwrap().last().unwrap()["role"],
            "tool"
        );
        reply(&mut continued, "write complete");
    });
    let result = command(
        &profile,
        &workspace,
        &endpoint,
        &["exec", "--json", "write proof"],
    )
    .output()
    .unwrap();
    assert!(!result.status.success());
    assert!(!workspace.join("proof.txt").exists());
    assert!(
        events(&result).last().unwrap()["error"]
            .as_str()
            .unwrap()
            .contains("interactive approval")
    );
    let mut interactive = command(&profile, &workspace, &endpoint, &["write proof"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    interactive
        .stdin
        .take()
        .unwrap()
        .write_all(b"yes\n/quit\n")
        .unwrap();
    let stdout = success(interactive.wait_with_output().unwrap());
    assert!(stdout.contains("write complete"));
    assert_eq!(
        std::fs::read_to_string(workspace.join("proof.txt")).unwrap(),
        "allowed"
    );
    server.join().unwrap();
}

#[test]
fn cli_reports_provider_spend_scope_in_json() {
    let temp = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = request(&stream);
        let body =
            r#"{"error":{"code":"project_spend_limit_exceeded","message":"private gateway text"}}"#;
        write!(stream, "HTTP/1.1 429 Too Many Requests\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
    });
    let output = command(
        &temp.path().join("cli"),
        temp.path(),
        &endpoint,
        &["exec", "--json", "hello"],
    )
    .output()
    .unwrap();
    assert!(!output.status.success());
    let events = events(&output);
    assert_eq!(
        events[events.len() - 2]["error_code"],
        "project_spend_limit_exceeded"
    );
    assert_eq!(
        events.last().unwrap()["error_code"],
        "project_spend_limit_exceeded"
    );
    assert!(!String::from_utf8_lossy(&output.stdout).contains("private gateway"));
    server.join().unwrap();
}

#[cfg(unix)]
#[test]
fn cli_sigint_cancels_the_turn_and_returns_130() {
    let temp = tempfile::tempdir().unwrap();
    let profile = temp.path().join("cli");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
    let (sender, seen) = std::sync::mpsc::channel();
    let server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let _ = request(&socket);
        start_sse(&mut socket);
        socket.flush().unwrap();
        sender.send(()).unwrap();
        match socket.read(&mut [0; 1]) {
            Ok(0) => {}
            Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {}
            result => panic!("expected the interrupted connection to close, got {result:?}"),
        }
    });
    let child = command(
        &profile,
        temp.path(),
        &endpoint,
        &["exec", "--json", "long turn"],
    )
    .spawn()
    .unwrap();
    seen.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(
        Command::new("/bin/kill")
            .args(["-INT", &child.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(130), "{output:?}");
    let frames = events(&output);
    assert_eq!(frames[frames.len() - 2]["type"], "turn.completed");
    assert_eq!(frames.last().unwrap()["error"], "interrupted");
    server.join().unwrap();
}

#[test]
fn cli_run_overrides_reach_model_without_leaking_into_resume() {
    let temp = tempfile::tempdir().unwrap();
    let profile = temp.path().join("cli");
    let workspace = temp.path();
    std::fs::create_dir_all(workspace.join(".aiclaw")).unwrap();
    std::fs::write(
        workspace.join(".aiclaw/memory.md"),
        "workspace-memory-marker",
    )
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let mut requests = vec![];
        for _ in 0..2 {
            let (mut socket, _) = listener.accept().unwrap();
            requests.push(request(&socket));
            reply(&mut socket, "ok");
        }
        requests
    });
    success(
        command(
            &profile,
            workspace,
            &endpoint,
            &[
                "exec",
                "--max-tokens=9000",
                "--max-seconds=60",
                "--max-cost-usd=0.05",
                "--usd-per-million=5",
                "--effort",
                "high",
                "--verbosity=low",
                "--service-tier",
                "flex",
                "--approval",
                "never",
                "--memory-reads",
                "off",
                "--web-search",
                "off",
                "--reasoning-summary",
                "none",
                "first",
            ],
        )
        .output()
        .unwrap(),
    );
    success(
        command(
            &profile,
            workspace,
            &endpoint,
            &["exec", "resume", "--last", "next"],
        )
        .output()
        .unwrap(),
    );
    let requests = server.join().unwrap();
    assert!(
        !requests[0]["messages"]
            .to_string()
            .contains("workspace-memory-marker")
    );
    assert!(
        requests[1]["messages"]
            .to_string()
            .contains("workspace-memory-marker")
    );
    for hint in ["remaining=9000 tokens", "timeLeft=", "estimatedUsdLeft=0.050000"] {
        assert!(requests[0]["messages"].to_string().contains(hint));
        assert!(!requests[1]["messages"].to_string().contains(hint));
    }
    for (key, expected) in [
        ("reasoning_effort", "high"),
        ("verbosity", "low"),
        ("service_tier", "flex"),
    ] {
        assert_eq!(requests[0][key], expected);
        assert!(requests[1].get(key).is_none());
    }
    for flag in [
        "--max-tokens",
        "--max-seconds",
        "--max-cost-usd",
        "--usd-per-million",
        "--effort",
        "--approval",
        "--web-search",
        "--verbosity",
        "--service-tier",
        "--memory-reads",
        "--reasoning-summary",
    ] {
        let bad = command(
            &profile,
            workspace,
            &endpoint,
            &["exec", flag, "bad", "hello"],
        )
        .output()
        .unwrap();
        assert!(!bad.status.success());
        assert!(String::from_utf8_lossy(&bad.stderr).contains(flag));
    }
}
