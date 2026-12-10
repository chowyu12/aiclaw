use std::sync::Arc;

use base64::prelude::*;
use futures_util::{SinkExt, StreamExt};
use reqwest::header::HeaderValue;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, copy_bidirectional},
    net::{TcpListener, TcpStream},
    process::Command,
};
use tokio_rustls::TlsAcceptor;
use tokio_tungstenite::{
    accept_hdr_async,
    tungstenite::{
        Message,
        handshake::server::{Request, Response},
    },
};

use super::*;

const TARGET: &str = "AICLAW_TEST_WEBSOCKET_TARGET";
const TRUST_ROOT: &str = "AICLAW_TEST_WEBSOCKET_TRUST_ROOT";

#[test]
fn handshake_requires_exact_accept_and_no_unrequested_protocol_or_extensions() {
    let mut headers = HeaderMap::new();
    headers.insert(header::UPGRADE, HeaderValue::from_static("WebSocket"));
    headers.insert(
        header::CONNECTION,
        HeaderValue::from_static("keep-alive, uPgRaDe"),
    );
    headers.insert(
        header::SEC_WEBSOCKET_ACCEPT,
        HeaderValue::from_static("fixture"),
    );
    assert!(valid_headers(&headers, "fixture"));
    assert!(!valid_headers(&headers, "other"));
    headers.append(
        header::SEC_WEBSOCKET_ACCEPT,
        HeaderValue::from_static("fixture"),
    );
    assert!(!valid_headers(&headers, "fixture"));
    headers.insert(
        header::SEC_WEBSOCKET_ACCEPT,
        HeaderValue::from_static("fixture"),
    );
    headers.insert(
        header::SEC_WEBSOCKET_PROTOCOL,
        HeaderValue::from_static("unsolicited"),
    );
    assert!(!valid_headers(&headers, "fixture"));
    headers.remove(header::SEC_WEBSOCKET_PROTOCOL);
    headers.insert(
        header::SEC_WEBSOCKET_EXTENSIONS,
        HeaderValue::from_static("permessage-deflate"),
    );
    assert!(!valid_headers(&headers, "fixture"));
    headers.remove(header::SEC_WEBSOCKET_EXTENSIONS);
    headers.insert(
        header::CONNECTION,
        HeaderValue::from_static("contains-upgrade"),
    );
    assert!(!valid_headers(&headers, "fixture"));
}

#[tokio::test]
async fn secure_websocket_obeys_https_proxy_and_no_proxy() {
    if let Ok(target) = std::env::var(TARGET) {
        let encoded = std::env::var(TRUST_ROOT).unwrap();
        let der = BASE64_STANDARD.decode(encoded).unwrap();
        let trust = reqwest::Certificate::from_der(&der).unwrap();
        let client = client().tls_certs_only([trust]).build().unwrap();
        let mut ws = connect(&client, Url::parse(&target).unwrap())
            .await
            .unwrap();
        ws.send(Message::text("request")).await.unwrap();
        assert_eq!(ws.next().await.unwrap().unwrap(), Message::text("reply"));
        ws.close(None).await.unwrap();
        return;
    }

    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = origin.local_addr().unwrap();
    let target = format!(
        "wss://localhost:{}/events?ticket=fixture-ticket",
        address.port()
    );
    let certified = rcgen::generate_simple_self_signed(["localhost".into()]).unwrap();
    let encoded = BASE64_STANDARD.encode(certified.cert.der());
    let acceptor = fixture_tls(certified);
    let server = tokio::spawn(async move {
        for _ in 0..2 {
            let (stream, _) = origin.accept().await.unwrap();
            let tls = acceptor.accept(stream).await.unwrap();
            let mut ws = accept_hdr_async(tls, |request: &Request, response: Response| {
                assert_eq!(request.uri().path(), "/events");
                assert_eq!(request.uri().query(), Some("ticket=fixture-ticket"));
                assert!(!request.headers().contains_key(header::PROXY_AUTHORIZATION));
                Ok(response)
            })
            .await
            .unwrap();
            assert_eq!(ws.next().await.unwrap().unwrap(), Message::text("request"));
            ws.send(Message::text("reply")).await.unwrap();
            assert!(ws.next().await.unwrap().unwrap().is_close());
        }
    });
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_url = format!(
        "http://fixture-user:fixture-password@{}",
        proxy.local_addr().unwrap()
    );
    let tunnel = tokio::spawn(async move {
        let (incoming, _) = proxy.accept().await.unwrap();
        let mut incoming = BufReader::new(incoming);
        let mut line = String::new();
        incoming.read_line(&mut line).await.unwrap();
        assert_eq!(
            line.trim(),
            format!("CONNECT localhost:{} HTTP/1.1", address.port())
        );
        let auth = format!(
            "Basic {}",
            BASE64_STANDARD.encode("fixture-user:fixture-password")
        );
        let mut authorized = false;
        loop {
            line.clear();
            assert_ne!(incoming.read_line(&mut line).await.unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            if let Some((name, value)) = line.split_once(':')
                && name.eq_ignore_ascii_case("proxy-authorization")
            {
                authorized = value.trim() == auth;
            }
        }
        assert!(authorized);
        let mut upstream = TcpStream::connect(address).await.unwrap();
        incoming
            .get_mut()
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await
            .unwrap();
        copy_bidirectional(&mut incoming, &mut upstream)
            .await
            .unwrap();
    });

    run_child(&target, &encoded, &proxy_url, "").await;
    time::timeout(Duration::from_secs(10), tunnel)
        .await
        .unwrap()
        .unwrap();
    // The proxy listener is now closed. With NO_PROXY a second handshake must
    // still complete against the same TLS origin.
    run_child(&target, &encoded, &proxy_url, "localhost").await;
    time::timeout(Duration::from_secs(10), server)
        .await
        .unwrap()
        .unwrap();
}

#[allow(deprecated)]
fn fixture_tls(certified: rcgen::CertifiedKey<rcgen::KeyPair>) -> TlsAcceptor {
    let key = rustls::pki_types::PrivatePkcs8KeyDer::from(certified.signing_key.serialize_der());
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(vec![certified.cert.der().clone()], key.into())
    .unwrap();
    TlsAcceptor::from(Arc::new(config))
}

async fn run_child(target: &str, encoded: &str, proxy: &str, bypass: &str) {
    // Isolate environment changes from the parallel Rust test runner.
    let mut child = Command::new(std::env::current_exe().unwrap());
    child
        .args([
            "--exact",
            "channels::socket::tests::secure_websocket_obeys_https_proxy_and_no_proxy",
            "--nocapture",
        ])
        .env(TARGET, target)
        .env(TRUST_ROOT, encoded)
        .env_remove("https_proxy")
        .env("HTTPS_PROXY", proxy)
        .env_remove("no_proxy")
        .env("NO_PROXY", bypass)
        .env_remove("ALL_PROXY")
        .env_remove("all_proxy")
        .kill_on_drop(true);
    let output = time::timeout(Duration::from_secs(20), child.output())
        .await
        .unwrap()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
