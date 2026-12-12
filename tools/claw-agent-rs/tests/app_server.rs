use std::{
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

use chrono::DateTime;
use rusqlite::Connection;
use serde_json::{Value, json};

fn exchange(data_home: &Path, input: &str) -> Vec<Value> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_aiclaw-app-server"))
        .arg("serve")
        .arg(format!("--data-home={}", data_home.display()))
        .arg(format!(
            "--app-db={}",
            data_home.join("aiclaw.db").display()
        ))
        .env_remove("AICLAW_MASTER_KEY")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{:?}", output.status);
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn timestamp_millis(value: &Value) -> i64 {
    DateTime::parse_from_rfc3339(value.as_str().unwrap())
        .unwrap()
        .timestamp_millis()
}

#[test]
fn session_catalog_reads_existing_databases_without_migrating_them() {
    let data_home = tempfile::tempdir().unwrap();
    let database = data_home.path().join("sessions.db");
    let input = concat!(
        "{\"id\":1,\"method\":\"session/list\"}\n",
        "{\"id\":2,\"method\":\"session/listArchived\"}\n",
        "{\"id\":3,\"method\":\"shutdown\"}\n",
    );
    let missing = exchange(data_home.path(), input);
    assert_eq!(missing[0]["result"]["sessions"], json!([]));
    assert!(!database.exists());

    let db = Connection::open(database).unwrap();
    db.execute_batch(
        "CREATE TABLE sessions (
           id TEXT, title TEXT, created_at INTEGER, updated_at INTEGER,
           workdir TEXT, model TEXT, turn_count INTEGER, config TEXT
         );
         INSERT INTO sessions VALUES
           ('parent', 'Original', 0, 1000, '/workspace', 'model', 1, '{}'),
           ('child', 'Follow-up', 0, 2500, '/workspace', 'model', 2, '{\"parentId\":\"parent\"}');",
    )
    .unwrap();
    let legacy = exchange(data_home.path(), input);
    let active = legacy[0]["result"]["sessions"].as_array().unwrap();
    assert_eq!(active.len(), 2);
    assert_eq!(active[0]["id"], "child");
    assert_eq!(active[0]["parentId"], "parent");
    assert_eq!(timestamp_millis(&active[0]["updatedAt"]), 2500);
    assert_eq!(legacy[1]["result"]["sessions"], json!([]));

    db.execute_batch(
        "ALTER TABLE sessions ADD COLUMN archived_at INTEGER NOT NULL DEFAULT 0;
         UPDATE sessions SET archived_at = 3000 WHERE id = 'child';",
    )
    .unwrap();
    let current = exchange(data_home.path(), input);
    assert_eq!(
        current[0]["result"]["sessions"].as_array().unwrap().len(),
        1
    );
    assert_eq!(current[0]["result"]["sessions"][0]["id"], "parent");
    assert_eq!(current[1]["result"]["sessions"][0]["id"], "child");
    assert_eq!(
        timestamp_millis(&current[1]["result"]["sessions"][0]["archivedAt"]),
        3000
    );
}

#[test]
fn line_protocol_reports_errors_and_stops_at_shutdown() {
    let data_home = tempfile::tempdir().unwrap();
    let responses = exchange(
        data_home.path(),
        concat!(
            "{\n",
            "[]\n",
            "{\"id\":\"host-1\",\"method\":\"initialize\"}\n",
            "{\"id\":1,\"method\":\"unknown\"}\n",
            "{\"method\":\"notification\"}\n",
            "{\"id\":2,\"method\":\"shutdown\"}\n",
            "{\"id\":3,\"method\":\"initialize\"}\n",
        ),
    );
    assert_eq!(responses.len(), 5);
    assert_eq!(responses[0]["error"]["code"], -32700);
    assert_eq!(responses[1]["error"]["code"], -32600);
    assert_eq!(responses[2]["id"], "host-1");
    assert_eq!(responses[2]["result"]["dataHome"], json!(data_home.path()));
    assert_eq!(responses[3]["error"]["code"], -32601);
    assert_eq!(responses[4]["result"], json!({}));
}

#[test]
fn session_mutations_preserve_legacy_data_and_commit_archive_as_one_operation() {
    let data_home = tempfile::tempdir().unwrap();
    let db = Connection::open(data_home.path().join("sessions.db")).unwrap();
    db.execute_batch(
        r#"CREATE TABLE sessions (
          id TEXT PRIMARY KEY, title TEXT, created_at INTEGER, updated_at INTEGER,
          workdir TEXT, model TEXT, turn_count INTEGER, config TEXT, messages TEXT
        );
        INSERT INTO sessions VALUES
          ('root', 'Original', 100, 500, '/project', 'model', 1, '{}', '[1]'),
          ('a', 'Child A', 200, 300, '/project', 'model', 2, '{"parentId":"root"}', '[]'),
          ('b', 'Child B', 300, 450, '/project', 'model', 1, '{"parentId":"root"}', '[]'),
          ('c', 'Grandchild', 400, 600, '/project', 'model', 0, '{"parentId":"b"}', '[]'),
          ('other', 'Another session', 200, 400, '/other', 'model', 0, '{}', '[]');"#,
    )
    .unwrap();
    let run = |method, params| {
        let request = json!({"id": 1, "method": method, "params": params});
        exchange(data_home.path(), &format!("{request}\n")).remove(0)
    };

    assert_eq!(
        run(
            "session/rename",
            json!({"sessionId":"root","title":" \n 新名称  "})
        )["result"],
        json!({"sessionId": "root", "title": "新名称"})
    );
    assert_eq!(
        run(
            "session/rename",
            json!({"sessionId":"root","title":"two\nlines"})
        )["error"]["code"],
        -32602
    );
    assert_eq!(
        run(
            "session/rename",
            json!({"sessionId":"unknown","title":"Missing"})
        )["error"]["code"],
        -32602
    );

    let stored = db
        .query_row(
            "SELECT title, manual_title, updated_at, messages FROM sessions WHERE id = 'root'",
            [],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(
        stored,
        ("新名称".into(), "新名称".into(), 500, "[1]".into())
    );

    let archive = json!({"sessionId":"root","archived":true});
    let order = json!(["c", "b", "a", "root"]);
    assert_eq!(
        run("session/archive", archive.clone())["result"]["sessions"],
        order
    );
    let remaining = run("session/list", json!({}));
    let remaining = remaining["result"]["sessions"].as_array().unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0]["id"], "other");
    assert_eq!(
        run(
            "session/archive",
            json!({"sessionId":"root","archived":false})
        )["result"]["sessions"],
        order
    );

    db.execute_batch(
        "CREATE TRIGGER reject_archive BEFORE UPDATE OF archived_at ON sessions
         WHEN NEW.id = 'b' BEGIN SELECT RAISE(ABORT, 'fixture conflict'); END;",
    )
    .unwrap();
    assert_eq!(run("session/archive", archive)["error"]["code"], -32603);
    assert_eq!(
        run("session/listArchived", json!({}))["result"]["sessions"],
        json!([])
    );
}

#[test]
fn session_history_uses_transcript_and_restores_nested_evidence() {
    let data_home = tempfile::tempdir().unwrap();
    let db = Connection::open(data_home.path().join("sessions.db")).unwrap();
    db.execute_batch(
        "CREATE TABLE sessions (id TEXT, config TEXT, messages TEXT);
         CREATE TABLE transcript (session_id TEXT, sequence INTEGER, body TEXT);
         CREATE TABLE work_state (session_id TEXT, kind TEXT, body TEXT);",
    )
    .unwrap();
    db.execute(
        "INSERT INTO sessions VALUES (?, ?, ?)",
        [
            "s",
            r#"{"model":{"model":"configured"}}"#,
            r#"[{"Role":"user","Content":"compacted checkpoint"}]"#,
        ],
    )
    .unwrap();
    let transcript = [
        json!({"Role":"system","Content":"internal"}),
        json!({"Role":"user","ID":"u","RequestID":"r1","At":25,"Content":"augmented","Shown":{
            "Text":"原文","Images":["YQ=="],"References":[{"ID":"older","Title":"旧会话"}]
        }}),
        json!({"Role":"user","Content":"hidden","Shown":{"Hidden":true}}),
        json!({"Role":"assistant","ID":"a","Content":"结果","sampling":{
            "id":"sample","kind":"llm","model":"actual","firstByteMs":0
        },"ToolCalls":[
            {"id":"exec-id","name":"exec","arguments":"{\"title\":\"Run check\"}"},
            {"id":"missing","name":"read_file","arguments":"{\"path\":\"note.txt\"}"}
        ]}),
        json!({"Role":"tool","ToolCallID":"exec-id","Content":"Generated and saved to generated/image-20261210-122030.png (8 KB)",
            "sampling":{"id":"step","kind":"toolCall","durationMs":42}}),
        json!({"Role":"assistant","ToolCalls":[{"id":"search","name":"web_search","arguments":"{\"query\":\"weather\"}"}]}),
        json!({"Role":"tool","ToolCallID":"search","Content":json!({
            "provider":"fixture","query":"weather","results":[
                {"url":"https://example.com/weather#one","title":" Weather "},
                {"url":"https://example.com/weather#two","title":"Duplicate"},
                {"url":"https://@example.com/weather","title":"Credentials"},
                {"url":"file:///weather","title":"Local file"}
            ]
        }).to_string()}),
    ];
    for (sequence, message) in transcript.iter().enumerate().rev() {
        db.execute(
            "INSERT INTO transcript VALUES (?, ?, ?)",
            rusqlite::params!["s", sequence, message.to_string()],
        )
        .unwrap();
    }
    for (kind, evidence) in [
        (
            "code-trace:exec-id",
            json!([{"id":"child","kind":"toolCall","toolName":"list_dir"}]),
        ),
        (
            "ui-phase:step",
            json!([{"id":"phase","kind":"phase","durationMs":10},{"id":"sample","kind":"llm"}]),
        ),
    ] {
        db.execute(
            "INSERT INTO work_state VALUES (?, ?, ?)",
            ["s", kind, &evidence.to_string()],
        )
        .unwrap();
    }

    let req = "{\"id\":1,\"method\":\"session/history\",\"params\":{\"sessionId\":\"s\"}}\n";
    let response = exchange(data_home.path(), req);
    let items = response[0]["result"]["items"].as_array().unwrap();
    assert_eq!(
        items
            .iter()
            .map(|item| item["id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "u",
            "sample",
            "a",
            "step",
            "child",
            "phase",
            "tool_h3001",
            "llm_h5",
            "tool_h5000"
        ]
    );
    assert_eq!(
        items[0],
        json!({"id":"u","kind":"userMessage","requestId":"r1","text":"原文","at":25,"images":["YQ=="],"references":[{"id":"older","title":"旧会话"}]})
    );
    assert_eq!(items[1]["firstByteMs"], 0);
    assert_eq!(items[1]["model"], "actual");
    assert_eq!(items[3]["durationMs"], 42);
    assert_eq!(
        items[3]["artifacts"],
        json!(["generated/image-20261210-122030.png"])
    );
    assert_eq!(items[4]["parentId"], "step");
    assert_eq!(items[6]["toolFailed"], true);
    assert_eq!(items[6]["seq"], 4);
    assert_eq!(
        items[8]["sources"],
        json!([{"title":"Weather","url":"https://example.com/weather","snippet":""}])
    );

    db.execute_batch("DROP TABLE transcript; DROP TABLE work_state;")
        .unwrap();
    let response = exchange(data_home.path(), req);
    assert_eq!(
        response[0]["result"]["items"][0]["text"],
        "compacted checkpoint"
    );
}

#[test]
fn session_start_and_resume_preserve_workspace_and_persist_refresh() {
    let data_home = tempfile::tempdir().unwrap();
    let workspace = data_home.path().join("project");
    let run = |method, params| {
        let request = json!({"id": 1, "method": method, "params": params});
        exchange(data_home.path(), &format!("{request}\n")).remove(0)
    };
    let started = run(
        "session/start",
        json!({
            "title": "  New session ",
            "workdir": workspace,
            "model": {"providerId": 7, "model":"original", "reasoningEffort":"high", "apiKey":"discard-me"},
            "mcpServers":{"old":{}},
            "skillDirs":["old-skill"],
            "enableAttachments":true,
            "locale":"zh-CN",
            "enabledBuiltins":["read_file"],
            "approvalPolicy":"always",
        }),
    );
    let id = started["result"]["sessionId"].as_str().unwrap();
    assert!(workspace.is_dir());
    assert_eq!(started["result"]["model"], "original");
    assert_eq!(started["result"]["providerId"], 7);
    assert_eq!(started["result"]["reasoningEffort"], "high");
    assert_eq!(started["result"]["workspace"], json!(workspace));
    let db = Connection::open(data_home.path().join("sessions.db")).unwrap();
    let read = || {
        db.query_row(
            "SELECT config, messages, updated_at, title FROM sessions WHERE id = ?",
            [id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )
        .unwrap()
    };
    let (original, _, updated_at, title) = read();
    assert_eq!(title, "New session");
    assert!(!original.contains("discard-me"));
    db.execute(
        "UPDATE sessions SET messages = ? WHERE id = ?",
        [r#"[{"Role":"user","Content":"old message"}]"#, id],
    )
    .unwrap();
    let bad = run(
        "session/resume",
        json!({
            "sessionId":id, "refresh":{"recoveryModel":{"model":"missing-provider"}}
        }),
    );
    assert_eq!(bad["error"]["code"], -32602);
    assert_eq!(read().0, original);
    let first_resume = run("session/resume", json!({"sessionId":id}));
    assert_eq!(first_resume["result"], started["result"]);
    let recovered = run(
        "session/resume",
        json!({
            "sessionId":id, "refresh":{"recoveryModel":{"providerId":9,"model":"recovered"}}
        }),
    );
    assert_eq!(recovered["result"]["model"], "recovered");
    assert_eq!(recovered["result"]["providerId"], 9);
    let (saved, messages, last_update, _) = read();
    let mut saved: Value = serde_json::from_str(&saved).unwrap();
    let mut original: Value = serde_json::from_str(&original).unwrap();
    saved.as_object_mut().unwrap().remove("model");
    original.as_object_mut().unwrap().remove("model");
    assert_eq!(saved, original);
    assert!(messages.contains("old message"));
    assert_eq!(updated_at, last_update);
    let refreshed = run(
        "session/resume",
        json!({
            "sessionId":id, "refresh":{
                "recoveryModel":{"providerId":8,"model":"replacement"},
                "mcpServers":{}, "skillDirs":[], "codeMode":true
            }
        }),
    );
    assert_eq!(refreshed["result"]["model"], "replacement");
    assert_eq!(refreshed["result"]["providerId"], 8);
    assert_eq!(refreshed["result"]["workspace"], json!(workspace));
    let (config, messages, last_update, _) = read();
    let config: Value = serde_json::from_str(&config).unwrap();
    assert_eq!(config["mcpServers"], json!({}));
    assert_eq!(config["skillDirs"], json!([]));
    assert_eq!(config["enabledBuiltins"], json!(["read_file"]));
    assert_eq!(config["codeMode"], true);
    assert!(config.get("locale").is_none());
    assert_eq!(config["approvalPolicy"], "always");
    assert!(messages.contains("old message"));
    assert_eq!(updated_at, last_update);
    assert_eq!(
        run("session/resume", json!({"sessionId":id}))["result"],
        refreshed["result"]
    );

    run("session/archive", json!({"sessionId":id,"archived":true}));
    assert_eq!(
        run("session/resume", json!({"sessionId":id}))["error"]["code"],
        -32602
    );
    assert_eq!(
        run("session/history", json!({"sessionId":id}))["result"]["items"][0]["text"],
        "old message"
    );
}

#[test]
fn session_configure_is_atomic_and_preserves_saved_history() {
    let home = tempfile::tempdir().unwrap();
    let workspace = home.path().join("new-workspace");
    std::fs::create_dir(&workspace).unwrap();
    let run = |method, params| {
        let request = json!({"id":1,"method":method,"params":params});
        exchange(home.path(), &format!("{request}\n")).remove(0)
    };
    let started = run(
        "session/start",
        json!({"model":{
            "model":"first", "baseUrl":"http://127.0.0.1:1/v1", "apiProtocol":"responses",
            "capabilities":{"reasoning":"supported","reasoningEfforts":"low,high"}
        }}),
    );
    let id = started["result"]["sessionId"].as_str().unwrap();
    let db = Connection::open(home.path().join("sessions.db")).unwrap();
    db.execute("UPDATE sessions SET messages=?1,config=json_set(config,'$.contextUsage',json('{}')) WHERE id=?2",
        [r#"[{"Role":"user","Content":"persisted"}]"#, id]).unwrap();
    let read = || -> Value {
        let config: String = db
            .query_row("SELECT config FROM sessions WHERE id=?", [id], |r| r.get(0))
            .unwrap();
        serde_json::from_str(&config).unwrap()
    };
    let old = read();
    let bad = run(
        "session/configure",
        json!({"sessionId":id,"model":{
        "model":"bad","baseUrl":"file:///tmp"
    },"workspace":workspace}),
    );
    assert_eq!(bad["error"]["code"], -32602);
    assert_eq!(read(), old);

    let tuned = run(
        "session/configure",
        json!({"sessionId":id,"reasoningEffort":"high"}),
    );
    assert_eq!(tuned["result"]["model"]["reasoningExplicit"], true);
    assert_eq!(read()["contextUsage"], json!({}));
    let rejected = run(
        "session/configure",
        json!({"sessionId":id,"reasoningEffort":"ultra"}),
    );
    assert_eq!(rejected["error"]["code"], -32602);
    assert_eq!(read()["model"]["reasoningEffort"], "high");

    let selected = run(
        "session/configure",
        json!({"sessionId":id,"workspace":workspace,"model":{
            "model":"second","contextWindow":100000
        }}),
    );
    assert_eq!(selected["result"]["model"]["model"], "second");
    assert_eq!(
        selected["result"]["model"]["baseUrl"],
        "http://127.0.0.1:1/v1"
    );
    assert_eq!(selected["result"]["model"]["apiProtocol"], "responses");
    assert!(read().get("contextUsage").is_none());
    let resumed = run("session/resume", json!({"sessionId":id}));
    assert_eq!(resumed["result"]["workspace"], json!(workspace));
    assert_eq!(resumed["result"]["model"], "second");
    assert_eq!(
        run("session/history", json!({"sessionId":id}))["result"]["items"][0]["text"],
        "persisted"
    );
    run("session/configure", json!({"sessionId":id,"workspace":""}));
    assert!(
        run("session/resume", json!({"sessionId":id}))["result"]
            .get("workspace")
            .is_none()
    );
}

#[test]
fn bailian_channels_reject_credentials_for_the_wrong_billing_plan() {
    let home = tempfile::tempdir().unwrap();
    let request = |method, params| {
        let frame = json!({"id":1,"method":method,"params":params});
        exchange(home.path(), &format!("{frame}\n")).remove(0)
    };
    let plan_url = "https://token-plan.cn-beijing.maas.aliyuncs.com/compatible-mode/v1";
    let payg_url = "https://dashscope.aliyuncs.com/compatible-mode/v1";
    for (kind, endpoint, key) in [
        ("qwen-token-plan", payg_url, "sk-sp-fixture"),
        ("qwen-token-plan", plan_url, "sk-payg-fixture"),
        ("qwen", payg_url, "sk-sp-fixture"),
    ] {
        let result = request("provider/create",
            json!({"name":"wrong billing plan","type":kind,"baseUrl":endpoint,"apiKey":key}));
        assert!(result["error"]["message"].is_string(), "{result}");
    }
    let created = request("provider/create", json!({
        "name":"Token Plan","type":"qwen-token-plan","baseUrl":plan_url,
        "apiKey":"sk-sp-fixture","models":["qwen-fixture"]
    }));
    let id = created["result"]["id"].as_i64().expect("created provider");
    assert_eq!(created["result"]["apiKeySet"], true);
    assert!(!created.to_string().contains("sk-sp-fixture"));
    let changed = request("provider/update", json!({"id":id,"type":"qwen","baseUrl":payg_url}));
    assert!(changed["error"]["message"].is_string(), "{changed}");
}

#[test]
fn provider_mutations_encrypt_credentials_and_keep_existing_sessions() {
    let home = tempfile::tempdir().unwrap();
    let run = |method, params| {
        let request = json!({"id":1,"method":method,"params":params});
        let response = exchange(home.path(), &format!("{request}\n")).remove(0);
        let wire = response.to_string();
        assert!(!wire.contains("sensitive-fixture-key"));
        assert!(!wire.contains("enc:v1:"));
        response
    };
    let listed = run("provider/list", json!({}));
    assert_eq!(listed["result"]["providers"], json!([]));
    assert!(!home.path().join("aiclaw.db").exists());
    let created = run(
        "provider/create",
        json!({
            "name":" Channel ", "type":"ollama","baseUrl":"http://localhost:11434/v1/",
            "apiKey":" sensitive-fixture-key ","apiProtocol":"chat-completions",
            "models":["qwen#vision@64"," QWEN#stt@128 ", "other"],
        }),
    );
    let provider = &created["result"];
    let id = provider["id"].as_i64().unwrap();
    assert_eq!(provider["name"], "Channel");
    assert_eq!(provider["models"], json!(["qwen#vision,stt@128", "other"]));
    assert_eq!(
        provider["modelRoutes"]["qwen"]["capabilities"]["vision"],
        "supported"
    );
    assert_eq!(provider["routingMode"], "manual");
    assert_eq!(provider["apiKeySet"], true);
    let db = Connection::open(home.path().join("aiclaw.db")).unwrap();
    let stored = || -> String {
        db.query_row("SELECT api_key FROM providers WHERE id=?", [id], |row| {
            row.get(0)
        })
        .unwrap()
    };
    let ciphertext = stored();
    assert!(ciphertext.starts_with("enc:v1:"));
    assert!(!ciphertext.contains("sensitive-fixture-key"));
    assert_eq!(
        std::fs::read_to_string(home.path().join("secret.key"))
            .unwrap()
            .trim()
            .len(),
        64
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(home.path().join("secret.key"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    let invalid = run(
        "provider/update",
        json!({"id":id,"baseUrl":"http://localhost:1234/v1"}),
    );
    assert_eq!(invalid["error"]["code"], -32602);
    assert_eq!(stored(), ciphertext);
    let disabled = run(
        "provider/update",
        json!({"id":id,"enabled":false,"name":"Renamed"}),
    );
    assert_eq!(disabled["result"]["name"], "Renamed");
    assert_eq!(disabled["result"]["enabled"], false);
    assert_eq!(stored(), ciphertext);

    let key_file = home.path().join("secret.key");
    let backup = std::fs::read(&key_file).unwrap();
    std::fs::remove_file(&key_file).unwrap();
    let no_key = run(
        "provider/create",
        json!({"name":"other","apiKey":"sensitive-fixture-key"}),
    );
    assert_eq!(no_key["error"]["code"], -32602);
    assert!(!key_file.exists());
    std::fs::write(key_file, backup).unwrap();

    let session = run(
        "session/start",
        json!({"model":{"providerId":id,"model":"qwen"}}),
    );
    let session_id = session["result"]["sessionId"].as_str().unwrap();
    let cleared = run(
        "provider/update",
        json!({"id":id,"apiKey":"","baseUrl":"http://localhost:1234/v1"}),
    );
    assert_eq!(cleared["result"]["apiKeySet"], false);
    assert!(stored().is_empty());
    assert_eq!(
        run("provider/delete", json!({"id":id}))["result"],
        json!({})
    );
    assert_eq!(
        run("provider/list", json!({}))["result"]["providers"],
        json!([])
    );
    assert_eq!(
        run("session/list", json!({}))["result"]["sessions"][0]["id"],
        session_id
    );
    assert_eq!(
        run(
            "turn/start",
            json!({"sessionId":session_id,"text":"new input"})
        )["error"]["code"],
        -32602
    );
}

#[test]
fn legacy_provider_route_survives_first_rust_edit() {
    let home = tempfile::tempdir().unwrap();
    let db = Connection::open(home.path().join("aiclaw.db")).unwrap();
    db.execute_batch(
        "CREATE TABLE providers (id INTEGER PRIMARY KEY AUTOINCREMENT,name TEXT,type TEXT,base_url TEXT,
          api_key TEXT,models TEXT,enabled INTEGER,api_protocol TEXT);
         INSERT INTO providers VALUES
           (7,'compat','claude','https://example.invalid/v1','legacy','[\"claude\"]',1,'chat-completions'),
           (8,'native','openai','https://example.invalid/v1','','[\"gpt\"]',1,'responses'),
           (9,'default','openai','https://example.invalid/v1','','[\"gpt\"]',1,'chat-completions');",
    ).unwrap();
    let run = |method, params| {
        let request = json!({"id":1,"method":method,"params":params});
        exchange(home.path(), &format!("{request}\n")).remove(0)["result"].clone()
    };
    let legacy = run("provider/list", json!({}));
    assert_eq!(
        legacy["providers"][0]["modelRoutes"]["claude"]["apiProtocol"],
        "chat-completions"
    );
    assert_eq!(legacy["providers"][1]["routingMode"], "manual");
    assert_eq!(legacy["providers"][2]["routingMode"], "auto");
    let updated = run("provider/update", json!({"id":9,"name":"renamed"}));
    assert_eq!(updated["name"], "renamed");
    let migrated = run("provider/list", json!({}));
    assert_eq!(migrated["providers"][0], legacy["providers"][0]);
    assert_eq!(migrated["providers"][1], legacy["providers"][1]);
}

#[tokio::test]
async fn session_search_streams_results_from_old_and_new_history_and_honors_cancel() {
    use std::sync::{Arc, Mutex};

    use aiclaw_app_server::runtime::Runtime;

    let home = tempfile::tempdir().unwrap();
    let db = Connection::open(home.path().join("sessions.db")).unwrap();
    db.execute_batch(
        "CREATE TABLE sessions (
            id TEXT PRIMARY KEY, title TEXT, created_at INTEGER, updated_at INTEGER,
            workdir TEXT, model TEXT, turn_count INTEGER, config TEXT, messages TEXT,
            archived_at INTEGER DEFAULT 0
        );
        CREATE TABLE transcript (
            session_id TEXT, message_id TEXT, body TEXT, sequence INTEGER PRIMARY KEY
        );",
    )
    .unwrap();
    let shown = json!({"ID":"shown","Role":"user","Content":"never find hidden prompt",
        "Shown":{"Text":format!("{}Straße附近{}", "路".repeat(32), "口".repeat(45))}});
    let put = |id: &str, title: &str, updated: i64, archived: i64, messages: Value| {
        db.execute(
            "INSERT INTO sessions VALUES (?,?,0,?,'/workspace','test',1,'{}',?,?)",
            rusqlite::params![id, title, updated, messages.to_string(), archived],
        )
        .unwrap();
    };
    put("body", "Calendar", 4000, 0, json!([shown]));
    put("title", "STRASSE notes", 3000, 0, json!([]));
    put(
        "indexed",
        "A chat",
        2000,
        0,
        json!([{"ID":"obsolete","Role":"user","Content":"obsolete checkpoint"}]),
    );
    put("archived", "STRASSE archived", 5000, 4000, json!([]));
    put(
        "hidden",
        "Background",
        1000,
        0,
        json!([
            {"ID":"s","Role":"system","Content":"STRASSE"},
            {"ID":"u","Role":"user","Content":"STRASSE","Shown":{"Hidden":true,"Text":"STRASSE"}},
            {"Role":"assistant","Content":"STRASSE was mentioned in the logs"},
        ]),
    );
    db.execute(
        "INSERT INTO transcript VALUES ('indexed','tool',?,1)",
        [
            json!({"ID":"tool","Role":"tool","Content":"See Straße.","ToolCallID":"tool-request"})
                .to_string(),
        ],
    )
    .unwrap();
    let runtime = Runtime::new(home.path().to_owned(), None);
    let frame = |keyword: &str, request_id: &str| {
        json!({
            "id":1,"method":"session/search","params":{"requestId":request_id,"keyword":keyword}
        })
        .to_string()
    };
    let cancel = |runtime: &Runtime, request_id: &str| {
        let frame =
            json!({"id":2,"method":"session/search/cancel","params":{"requestId":request_id}});
        assert_eq!(
            runtime
                .dispatch(frame.to_string().as_bytes())
                .response
                .unwrap()["result"]["cancelled"],
            true
        );
    };

    let events = Arc::new(Mutex::new(Vec::<Value>::new()));
    let record = events.clone();
    let result = runtime
        .session_search_request(
            frame(" STRASSE ", "one").as_bytes(),
            Arc::new(move |event| record.lock().unwrap().push(event)),
        )
        .unwrap()
        .await;
    assert!(result["error"].is_null(), "{result}");
    let results = result["result"]["sessions"].as_array().unwrap();
    let ids: Vec<_> = results
        .iter()
        .map(|item| item["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["body", "title", "indexed", "hidden"]);
    assert_eq!(results[0]["matchItemId"], "shown");
    assert!(results[0]["snippet"].as_str().unwrap().starts_with('…'));
    assert!(results[0]["snippet"].as_str().unwrap().ends_with('…'));
    assert!(
        results[0]["snippet"]
            .as_str()
            .unwrap()
            .contains("Straße附近")
    );
    assert_eq!(results[2]["matchItemId"], "tool-request");
    assert_eq!(results[3]["matchItemId"], "msg_h2");

    let events = events.lock().unwrap().clone();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["method"], "session/searchPartial");
    assert_eq!(events[0]["params"]["requestId"], "one");
    assert_eq!(events[0]["params"]["keyword"], " STRASSE ");
    assert_eq!(events[0]["params"]["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(events[0]["params"]["sessions"][0]["id"], "title");
    assert_eq!(events[1]["params"]["sessions"][0]["id"], "body");

    for keyword in ["hidden prompt", "obsolete checkpoint", "STRASSE archived"] {
        let result = runtime
            .session_search_request(frame(keyword, "").as_bytes(), Arc::new(|_| {}))
            .unwrap()
            .await;
        assert_eq!(result["result"]["sessions"], json!([]));
    }
    cancel(&runtime, "early");
    let early = runtime
        .session_search_request(
            frame("STRASSE", "early").as_bytes(),
            Arc::new(|_| panic!("already cancelled")),
        )
        .unwrap()
        .await;
    assert!(early["error"].is_object());
    let copy = runtime.clone();
    let active = runtime
        .session_search_request(
            frame("STRASSE", "active").as_bytes(),
            Arc::new(move |_| {
                let payload =
                    br#"{"id":3,"method":"session/search/cancel","params":{"requestId":"active"}}"#;
                assert_eq!(
                    copy.dispatch(payload).response.unwrap()["result"]["cancelled"],
                    true
                );
            }),
        )
        .unwrap()
        .await;
    assert!(active["error"].is_object(), "{active}");

    let worker = runtime
        .session_search_request(
            frame("STRASSE", "replacement").as_bytes(),
            Arc::new(|_| panic!("old request was replaced")),
        )
        .unwrap();
    let replacement = runtime
        .session_search_request(frame("missing", "replacement").as_bytes(), Arc::new(|_| {}))
        .unwrap();
    assert!(worker.await["error"].is_object());
    assert_eq!(replacement.await["result"]["sessions"], json!([]));
}

#[test]
fn stdio_snapshot_negotiates_timeline_and_preserves_durable_history() {
    let data_home = tempfile::tempdir().unwrap();
    let db = Connection::open(data_home.path().join("sessions.db")).unwrap();
    db.execute_batch(
        r#"
        CREATE TABLE sessions (id TEXT, config TEXT, messages TEXT);
        INSERT INTO sessions VALUES
            ('known', '{"model":{"model":"fixture"}}',
             '[{"ID":"old","Role":"user","Content":"previous message"}]');
    "#,
    )
    .unwrap();
    let frames = exchange(
        data_home.path(),
        concat!(
            "{\"id\":1,\"method\":\"session/snapshot\",\"params\":{\"sessionId\":\"known\"}}\n",
            "{\"id\":2,\"method\":\"initialize\",\"params\":{\"liveTimeline\":true}}\n",
            "{\"id\":3,\"method\":\"session/snapshot\",\"params\":{\"sessionId\":\"known\"}}\n",
            "{\"id\":4,\"method\":\"session/snapshot\",\"params\":{\"sessionId\":\"unknown\"}}\n",
            "{\"id\":5,\"method\":\"shutdown\"}\n",
        ),
    );
    assert_eq!(frames[0]["error"]["code"], -32602);
    assert_eq!(frames[2]["id"], 3);
    assert_eq!(frames[2]["result"]["items"][0]["text"], "previous message");
    assert!(frames[2]["result"].get("turnId").is_none());
    assert_eq!(frames[3]["error"]["code"], -32602);
}
