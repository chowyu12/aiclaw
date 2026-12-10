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
