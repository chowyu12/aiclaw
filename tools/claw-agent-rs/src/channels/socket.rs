use std::{
    sync::{Arc, LazyLock},
    time::Duration,
};

use tokio::{net::TcpStream, time};
use tokio_tungstenite::{
    Connector, MaybeTlsStream, WebSocketStream, connect_async_tls_with_config,
    tungstenite::protocol::WebSocketConfig,
};

pub(super) type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;
pub(super) const FRAME_LIMIT: usize = 1024 * 1024;

// Select a provider explicitly because HTTP and mail can enable different rustls providers.
#[allow(deprecated)]
static TLS: LazyLock<Arc<rustls::ClientConfig>> = LazyLock::new(|| {
    let roots = rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    Arc::new(
        rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .expect("available TLS protocols")
        .with_root_certificates(roots)
        .with_no_client_auth(),
    )
});

pub(super) async fn connect(url: &str) -> Result<Socket, &'static str> {
    let config = WebSocketConfig::default()
        .max_message_size(Some(FRAME_LIMIT))
        .max_frame_size(Some(FRAME_LIMIT));
    time::timeout(
        Duration::from_secs(15),
        connect_async_tls_with_config(
            url,
            Some(config),
            false,
            Some(Connector::Rustls(TLS.clone())),
        ),
    )
    .await
    .map_err(|_| "消息服务连接超时")?
    .map(|(socket, _)| socket)
    .map_err(|_| "无法连接消息服务")
}
