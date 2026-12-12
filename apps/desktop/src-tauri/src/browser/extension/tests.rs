use super::*;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

async fn ready(bridge: &Bridge, expected: impl Fn(&Value) -> bool) {
    let mut status = bridge.status();
    time::timeout(Duration::from_secs(4), status.wait_for(expected))
        .await
        .unwrap()
        .unwrap();
}

async fn socket(port: u16, origin: &str) -> Result<Socket, tokio_tungstenite::tungstenite::Error> {
    let mut request = format!("ws://127.0.0.1:{port}/extension")
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert("Origin", origin.parse().unwrap());
    let stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await?;
    let (socket, _) = tokio_tungstenite::client_async(request, stream).await?;
    Ok(socket)
}

async fn hello(socket: &mut Socket, token: &str) -> Option<Value> {
    let challenge = receive(socket).await.unwrap();
    let nonce = challenge["nonce"].as_str().unwrap();
    let client_nonce = "0123456789abcdef0123456789abcdef";
    let key = hmac::Key::new(hmac::HMAC_SHA256, token.as_bytes());
    let proof = hex::encode(hmac::sign(&key, format!("ext:{nonce}").as_bytes()).as_ref());
    send(
        socket,
        json!({"type":"hello","nonce":client_nonce,"proof":proof,
        "extension":"1.2.1","userAgent":"Mozilla Chrome/124 Edg/124"}),
    )
    .await;
    let welcome = receive(socket).await?;
    assert_eq!(welcome["type"], "welcome");
    let proof = hex::decode(welcome["proof"].as_str().unwrap()).unwrap();
    hmac::verify(&key, format!("app:{client_nonce}").as_bytes(), &proof).unwrap();
    Some(welcome)
}

#[tokio::test]
async fn rejects_web_origins_pairs_reuses_legacy_token_and_serves_tabs() {
    // Bind and release an ephemeral socket so tests never occupy the user's extension port.
    let reserve = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = reserve.local_addr().unwrap().port();
    drop(reserve);
    let bridge = Bridge::new(port);
    let worker = tokio::spawn(bridge.clone().run());
    let token = "PreviousBase64UrlToken_a9";
    bridge.configure(Some(token.into()));
    ready(&bridge, |status| status["listening"] == true).await;

    assert!(socket(port, "https://page.example").await.is_err());
    let mut wrong = socket(port, ORIGIN).await.unwrap();
    assert!(hello(&mut wrong, "wrong token").await.is_none());
    assert_eq!(bridge.status().borrow()["browser"], "");

    let mut pairing = socket(port, ORIGIN).await.unwrap();
    assert_eq!(receive(&mut pairing).await.unwrap()["type"], "challenge");
    send(
        &mut pairing,
        json!({"type":"pair","version":1,"extension":"1.2.1"}),
    )
    .await;
    let offer = receive(&mut pairing).await.unwrap();
    assert_eq!(offer["type"], "pairOffer");
    assert_eq!(bridge.status().borrow()["pairingCode"], offer["code"]);
    send(&mut pairing, json!({"type":"pairAccept"})).await;
    assert_eq!(
        receive(&mut pairing).await.unwrap(),
        json!({"type":"paired","token":token})
    );

    let mut authenticated = socket(port, ORIGIN).await.unwrap();
    hello(&mut authenticated, token).await.unwrap();
    ready(&bridge, |status| status["browser"] == "Microsoft Edge").await;
    let tabs = tokio::spawn({
        let bridge = bridge.clone();
        async move { bridge.list_tabs().await }
    });
    let request = receive(&mut authenticated).await.unwrap();
    assert_eq!(request["op"], "tabs.list");
    send(
        &mut authenticated,
        json!({"id":request["id"],"ok":true,"result":[
            {"tabId":10,"title":"Test","url":"https://example.com","active":true},
            {"tabId":11,"title":"Settings","url":"chrome://settings"},
            {"tabId":12,"title":"Hidden credentials","url":"https://user:pass@example.com"}
        ]}),
    )
    .await;
    let result: Value = serde_json::from_str(&tabs.await.unwrap().unwrap()).unwrap();
    assert_eq!(
        result["tabs"],
        json!([{"tabId":10,"title":"Test","url":"https://example.com/","active":true}])
    );

    bridge.configure(Some("ReplacementToken_abcdefghijkl".into()));
    assert!(bridge.list_tabs().await.is_err());
    ready(&bridge, |status| {
        status["listening"] == true && status["browser"] == ""
    })
    .await;
    let mut rotated = socket(port, ORIGIN).await.unwrap();
    assert!(hello(&mut rotated, token).await.is_none());
    bridge.configure(None);
    ready(&bridge, |status| status["listening"] == false).await;
    worker.abort();
}

// Run with the bundled extension in an isolated Chromium profile. The fixture server
// must serve two pages with the titles and contents below.
#[tokio::test]
#[ignore = "requires an isolated Chrome or Edge profile and local fixture server"]
async fn native_extension_actions_and_cleanup() {
    use aiclaw_app_server::browser::{Action, Condition, ConditionTarget, ElementAction, Step};

    let fixture = std::env::var("AICLAW_BROWSER_FIXTURE").unwrap();
    let first = url::Url::parse(&fixture).unwrap();
    assert_eq!(first.host_str(), Some("127.0.0.1"));
    let second = first.join("second").unwrap();
    let bridge = Bridge::new(PORT);
    let worker = tokio::spawn(bridge.clone().run());
    bridge.configure(Some("isolated-native-fixture-token".into()));
    ready(&bridge, |state| state["listening"] == true).await;
    println!("EXTENSION_FIXTURE_LISTENING");
    let mut status = bridge.status();
    time::timeout(
        Duration::from_secs(40),
        status.wait_for(|state| {
            if let Some(code) = state["pairingCode"]
                .as_str()
                .filter(|code| !code.is_empty())
            {
                println!("EXTENSION_FIXTURE_PAIR {code}");
            }
            state["browser"] != ""
        }),
    )
    .await
    .unwrap()
    .unwrap();

    let sessions = Sessions::default();
    let next = AtomicU64::new(1);
    let action = |session, action| sessions.action(&bridge, session, action, &next);
    let tabs: Value =
        serde_json::from_str(&action("existing", Action::Tabs).await.unwrap()).unwrap();
    let existing = tabs["tabs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tab| tab["url"] == first.as_str())
        .expect("fixture tab missing")["tabId"]
        .as_u64()
        .unwrap();
    let adopted = action("existing", Action::UseTab(existing)).await.unwrap();
    assert!(adopted.contains("Edge test first") && adopted.contains("[1] button Inspect"));
    let extracted = action("existing", Action::Extract).await.unwrap();
    assert!(extracted.contains("First fixture body"));
    assert!(!extracted.contains("可操作元素"));

    action("parallel", Action::Tabs).await.unwrap();
    action("parallel", Action::UseTab(existing)).await.unwrap();
    let number = |text: &str, control: &str| {
        text.lines()
            .find_map(|line| {
                let (index, label) = line.strip_prefix('[')?.split_once("] ")?;
                (label == control || label.starts_with(&format!("{control}（")))
                    .then(|| index.parse::<u64>().unwrap())
            })
            .unwrap()
    };
    let choose = |index, operation| Action::Element { index, operation };
    let run = action(
        "existing",
        Action::Batch {
            steps: vec![
                Step {
                    index: number(&adopted, "input/text Name"),
                    operation: ElementAction::Type {
                        text: "Edge fixture".into(),
                        submit: false,
                    },
                },
                Step {
                    index: number(&adopted, "select Color"),
                    operation: ElementAction::Select("blue".into()),
                },
                Step {
                    index: 1,
                    operation: ElementAction::Click,
                },
            ],
            expect: Some(Condition {
                target: ConditionTarget::Text {
                    selector: Some("#result".into()),
                    value: "Edge fixture blue".into(),
                },
                timeout: Duration::from_secs(2),
            }),
        },
    )
    .await
    .unwrap();
    assert!(run.contains("已执行 3 步") && run.contains("Edge fixture blue"));
    assert!(
        action("existing", choose(1, ElementAction::Click))
            .await
            .is_err()
    );
    let clickable = number(&run, "button Inspect");
    let clicked = action("existing", choose(clickable, ElementAction::Click))
        .await
        .unwrap();
    assert!(clicked.contains("Clicked twice"));
    let scroll_position = |value: &str| {
        Action::Check(Condition {
            target: ConditionTarget::Text {
                selector: Some("#scroll".into()),
                value: value.into(),
            },
            timeout: Duration::from_secs(4),
        })
    };
    action("existing", scroll_position("At top")).await.unwrap();
    action("existing", Action::Scroll(2000)).await.unwrap();
    action("existing", scroll_position("Scrolled down"))
        .await
        .expect("the browser did not scroll down");
    action("existing", Action::Key("Home")).await.unwrap();
    let keyed = action("existing", scroll_position("At top"))
        .await
        .expect("Home did not scroll back to the top");
    let png = sessions.capture(&bridge, "existing").await.unwrap();
    assert!(png.starts_with(b"\x89PNG\r\n\x1a\n") && png.len() > 100);
    let downloads =
        std::path::PathBuf::from(std::env::var_os("AICLAW_BROWSER_FIXTURE_DOWNLOADS").unwrap());
    let download_link = number(&keyed, "a Download report");
    let mut completed = Vec::new();
    for _ in 0..2 {
        let result = action("existing", Action::Download(download_link))
            .await
            .unwrap();
        let receipt: Value = serde_json::from_str(result.lines().last().unwrap()).unwrap();
        let path = std::path::PathBuf::from(receipt["path"].as_str().unwrap());
        assert_eq!(path.parent().unwrap(), downloads);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "AIClaw receipt fixture\n"
        );
        completed.push(path);
    }
    assert_ne!(completed[0], completed[1]);
    assert_eq!(
        std::fs::read_to_string(downloads.join("receipt.txt")).unwrap(),
        "Existing file"
    );
    let failing = action(
        "existing",
        Action::Download(number(&keyed, "a Broken download")),
    )
    .await;
    assert!(failing.unwrap_err().contains("下载"));
    let stopping = async {
        let snapshot = action("parallel", Action::Snapshot).await.unwrap();
        action(
            "parallel",
            Action::Download(number(&snapshot, "a Slow download")),
        )
        .await
    };
    {
        tokio::pin!(stopping);
        tokio::select! {
            result = &mut stopping => panic!("download should still be pending: {result:?}"),
            () = wait_for_download_part(&downloads, true) => {}
        }
    }
    wait_for_download_part(&downloads, false).await;
    assert!(!downloads.join("slow.txt").exists());
    sessions.close("parallel");

    let premature = action(
        "existing",
        Action::Batch {
            steps: vec![
                Step {
                    index: number(&keyed, "a Go to second"),
                    operation: ElementAction::Click,
                },
                Step {
                    index: number(&keyed, "button Inspect"),
                    operation: ElementAction::Click,
                },
            ],
            expect: None,
        },
    )
    .await
    .unwrap_err();
    assert!(premature.contains("前 0 步已执行") && premature.contains("打开链接"));
    let fresh = action("existing", Action::Snapshot).await.unwrap();
    let opened = action(
        "existing",
        choose(number(&fresh, "a Go to second"), ElementAction::Click),
    )
    .await
    .unwrap();
    assert!(opened.contains("Second fixture body"));
    action("existing", Action::Back).await.unwrap();

    let moved = action("existing", Action::Navigate(second.clone()))
        .await
        .unwrap();
    assert!(moved.contains("Second fixture body"));
    let back = action("existing", Action::Back).await.unwrap();
    assert!(back.contains("First fixture body"));
    sessions.close("existing");
    let created = action("new", Action::Navigate(second.clone()))
        .await
        .unwrap();
    assert!(created.contains("Second fixture body"));
    sessions.close("new");

    let tab_listing = || async {
        let listing = bridge.list_tabs().await.unwrap();
        serde_json::from_str::<Value>(&listing).unwrap()
    };
    time::timeout(Duration::from_secs(8), async {
        loop {
            let list = tab_listing().await;
            let tabs = list["tabs"].as_array().unwrap();
            assert!(tabs.iter().any(|tab| tab["tabId"] == existing));
            if !tabs.iter().any(|tab| tab["url"] == second.as_str()) {
                break;
            }
            time::sleep(Duration::from_millis(75)).await;
        }
    })
    .await
    .unwrap();

    action("disconnect", Action::Navigate(second))
        .await
        .unwrap();
    action("disconnect-download", Action::Tabs).await.unwrap();
    let snapshot = action("disconnect-download", Action::UseTab(existing))
        .await
        .unwrap();
    let slow = action(
        "disconnect-download",
        Action::Download(number(&snapshot, "a Slow download")),
    );
    tokio::pin!(slow);
    tokio::select! {
        result = &mut slow => panic!("download should still be pending: {result:?}"),
        () = wait_for_download_part(&downloads, true) => {}
    }
    println!("EXTENSION_FIXTURE_DISCONNECT");
    bridge.configure(None);
    assert!(slow.await.is_err());
    ready(&bridge, |state| state["listening"] == false).await;
    wait_for_download_part(&downloads, false).await;
    assert!(!downloads.join("slow.txt").exists());
    worker.abort();
}

async fn wait_for_download_part(directory: &std::path::Path, expected: bool) {
    time::timeout(Duration::from_secs(12), async {
        loop {
            let found = std::fs::read_dir(directory).unwrap().any(|entry| {
                entry
                    .unwrap()
                    .path()
                    .extension()
                    .is_some_and(|ext| ext == "crdownload")
            });
            if found == expected {
                return;
            }
            time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap();
}
