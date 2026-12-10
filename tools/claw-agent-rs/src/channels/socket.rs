use std::time::Duration;

use reqwest::{
    Client, StatusCode, Upgraded, Url,
    header::{self, HeaderMap},
};
use tokio::time;
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        handshake::{client::generate_key, derive_accept_key},
        protocol::{Role, WebSocketConfig},
    },
};

use super::workers;

pub(super) type Socket = WebSocketStream<Upgraded>;
pub(super) const FRAME_LIMIT: usize = 1024 * 1024;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);

pub(super) fn client() -> reqwest::ClientBuilder {
    // The shared HTTP client preserves proxy routing and platform trust roots.
    // The WebSocket upgrade requires HTTP/1.1.
    workers::http_client().http1_only()
}

pub(super) async fn connect(client: &Client, mut url: Url) -> Result<Socket, &'static str> {
    let scheme = match url.scheme() {
        "ws" => "http",
        "wss" => "https",
        _ => return Err("消息服务地址协议无效"),
    };
    url.set_scheme(scheme).map_err(|_| "消息服务地址协议无效")?;
    let request = async {
        let key = generate_key();
        let response = client
            .get(url)
            .header(header::UPGRADE, "websocket")
            .header(header::CONNECTION, "Upgrade")
            .header(header::SEC_WEBSOCKET_VERSION, "13")
            .header(header::SEC_WEBSOCKET_KEY, &key)
            .send()
            .await
            .map_err(|_| "无法连接消息服务")?;
        if response.status() != StatusCode::SWITCHING_PROTOCOLS
            || !valid_headers(response.headers(), &derive_accept_key(key.as_bytes()))
        {
            return Err("消息服务 WebSocket 握手无效");
        }
        let stream = response
            .upgrade()
            .await
            .map_err(|_| "无法完成消息服务 WebSocket 握手")?;
        let config = WebSocketConfig::default()
            .max_message_size(Some(FRAME_LIMIT))
            .max_frame_size(Some(FRAME_LIMIT));
        Ok(WebSocketStream::from_raw_socket(stream, Role::Client, Some(config)).await)
    };
    time::timeout(HANDSHAKE_TIMEOUT, request)
        .await
        .map_err(|_| "消息服务连接超时")?
}

fn valid_headers(headers: &HeaderMap, expected: &str) -> bool {
    let mut accept = headers.get_all(header::SEC_WEBSOCKET_ACCEPT).iter();
    accept.next().is_some_and(|value| value == expected)
        && accept.next().is_none()
        && headers
            .get_all(header::CONNECTION)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(','))
            .any(|token| token.trim().eq_ignore_ascii_case("upgrade"))
        && headers
            .get(header::UPGRADE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.eq_ignore_ascii_case("websocket"))
        && !headers.contains_key(header::SEC_WEBSOCKET_EXTENSIONS)
        && !headers.contains_key(header::SEC_WEBSOCKET_PROTOCOL)
}

#[cfg(test)]
mod tests;
