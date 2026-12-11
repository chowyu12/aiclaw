use std::{
    collections::HashMap,
    net::{Ipv4Addr, SocketAddrV4},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use futures_util::{SinkExt, StreamExt};
use ring::hmac;
use serde_json::{Value, json};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{mpsc, oneshot, watch},
    task::JoinSet,
    time,
};
use tokio_tungstenite::{
    WebSocketStream, accept_hdr_async_with_config,
    tungstenite::{
        Message,
        handshake::server::{ErrorResponse, Request, Response},
        http::StatusCode,
        protocol::{CloseFrame, WebSocketConfig, frame::coding::CloseCode},
    },
};
use tokio_util::sync::CancellationToken;

mod download;
mod sessions;
pub(super) use sessions::Sessions;

pub(crate) const PORT: u16 = 17891;
const ORIGIN: &str = "chrome-extension://doofgbncfflbmekanpfocimbideeiadd";
const HEARTBEAT: Duration = Duration::from_secs(20);
const HANDSHAKE: Duration = Duration::from_secs(10);
const PAIRING: Duration = Duration::from_secs(180);
const MAX_CONNECTIONS: usize = 8;
const MAX_FRAME: usize = 32 * 1024 * 1024;

type Socket = WebSocketStream<TcpStream>;
type Receipt = oneshot::Sender<Result<Value, String>>;

struct RequestCommand {
    op: &'static str,
    args: Value,
    receipt: Receipt,
}

#[derive(Default)]
struct Active {
    listening: bool,
    error: Option<String>,
    peer: Option<Peer>,
    pairing: Option<Pairing>,
}

#[derive(Clone)]
struct Peer {
    id: u64,
    cancel: CancellationToken,
    user_agent: String,
    version: String,
    requests: mpsc::Sender<RequestCommand>,
}

struct Pairing {
    id: u64,
    cancel: CancellationToken,
    code: String,
}

pub(crate) struct Bridge {
    port: u16,
    selection: watch::Sender<Option<String>>,
    status: watch::Sender<Value>,
    active: Mutex<Active>,
    next: AtomicU64,
}

impl Bridge {
    pub(crate) fn new(port: u16) -> Arc<Self> {
        Arc::new(Self {
            port,
            selection: watch::channel(None).0,
            status: watch::channel(json!({"listening":false,"browser":"","extensionVersion":"","pairingCode":"","port":port})).0,
            active: Mutex::default(),
            next: AtomicU64::new(1),
        })
    }

    pub(crate) fn configure(&self, token: Option<String>) {
        self.update(|active| {
            if self.selection.send_if_modified(|selected| {
                if *selected == token {
                    return false;
                }
                *selected = token;
                true
            }) {
                if let Some(peer) = active.peer.take() {
                    peer.cancel.cancel();
                }
                if let Some(pair) = active.pairing.take() {
                    pair.cancel.cancel();
                }
                *active = Active::default();
            }
        });
    }

    pub(crate) fn selected(&self) -> bool {
        self.selection.borrow().is_some()
    }

    pub(crate) fn status(&self) -> watch::Receiver<Value> {
        self.status.subscribe()
    }

    fn update(&self, edit: impl FnOnce(&mut Active)) {
        let mut active = self.active.lock().unwrap();
        edit(&mut active);
        self.publish(&active);
    }

    fn update_selected(&self, token: &str, edit: impl FnOnce(&mut Active)) -> bool {
        let mut active = self.active.lock().unwrap();
        if self.selection.borrow().as_deref() != Some(token) {
            return false;
        }
        edit(&mut active);
        self.publish(&active);
        true
    }

    fn publish(&self, active: &Active) {
        self.status.send_replace(json!({
            "listening":active.listening,"port":self.port,
            "error":active.error,
            "browser":active.peer.as_ref().map(|peer| browser_name(&peer.user_agent)).unwrap_or_default(),
            "extensionVersion":active.peer.as_ref().map(|peer| peer.version.as_str()).unwrap_or_default(),
            "pairingCode":active.pairing.as_ref().map(|pair| pair.code.as_str()).unwrap_or_default(),
        }));
    }

    pub(crate) async fn run(self: Arc<Self>) {
        let mut selection = self.selection.subscribe();
        loop {
            let token = selection.borrow_and_update().clone();
            if let Some(token) = token {
                let changed = tokio::select! {
                    biased;
                    _ = selection.changed() => true,
                    _ = self.listen(&token) => false,
                };
                if changed {
                    continue;
                }
                self.update_selected(&token, |active| active.listening = false);
                tokio::select! {
                    _ = selection.changed() => {},
                    _ = time::sleep(Duration::from_secs(2)) => {},
                }
            } else {
                let _ = selection.changed().await;
            }
        }
    }

    async fn listen(self: &Arc<Self>, token: &str) {
        let address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, self.port);
        let listener = match TcpListener::bind(address).await {
            Ok(listener) => listener,
            Err(error) => {
                self.update_selected(token, |active| {
                    active.error = Some(if error.kind() == std::io::ErrorKind::AddrInUse {
                        format!("端口 {} 已被占用，请关闭占用它的程序", self.port)
                    } else {
                        "无法启动浏览器扩展连接".into()
                    })
                });
                time::sleep(Duration::from_secs(3)).await;
                return;
            }
        };
        if !self.update_selected(token, |active| {
            active.listening = true;
            active.error = None;
        }) {
            return;
        }
        let mut connections = JoinSet::new();
        loop {
            tokio::select! {
                _ = connections.join_next(), if !connections.is_empty() => {}
                connection = listener.accept(), if connections.len() < MAX_CONNECTIONS => {
                    let Ok((stream, _)) = connection else { return; };
                    let bridge = self.clone();
                    let token = token.to_owned();
                    connections.spawn(async move { bridge.connection(stream, &token).await; });
                }
            }
        }
    }

    async fn connection(self: Arc<Self>, stream: TcpStream, token: &str) {
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_FRAME))
            .max_frame_size(Some(MAX_FRAME));
        let Ok(Ok(mut socket)) = time::timeout(
            HANDSHAKE,
            accept_hdr_async_with_config(stream, origin, Some(config)),
        )
        .await
        else {
            return;
        };
        let Some(nonce) = random_hex::<16>() else {
            return;
        };
        if !send(&mut socket, json!({"type":"challenge","nonce":nonce})).await {
            return;
        }
        let Ok(Some(hello)) = time::timeout(HANDSHAKE, receive(&mut socket)).await else {
            close(&mut socket, 4007, "handshake timeout").await;
            return;
        };
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        if hello["type"] == "pair" {
            self.pair(id, token, &mut socket).await;
        } else if let Some(proof) = challenge_proof(token, &nonce, &hello) {
            if send(&mut socket, json!({"type":"welcome","proof":proof})).await {
                self.serve_peer(id, token, &hello, &mut socket).await;
            }
        } else {
            close(&mut socket, 4001, "bad proof").await;
        }
    }

    async fn pair(&self, id: u64, token: &str, socket: &mut Socket) {
        let mut entropy = [0_u8; 4];
        if getrandom::fill(&mut entropy).is_err() {
            return;
        }
        let code = (1000 + u32::from_be_bytes(entropy) % 9000).to_string();
        let cancel = CancellationToken::new();
        if !self.update_selected(token, |active| {
            if let Some(previous) = active.pairing.replace(Pairing {
                id,
                cancel: cancel.clone(),
                code: code.clone(),
            }) {
                previous.cancel.cancel();
            }
        }) {
            return;
        }
        if send(socket, json!({"type":"pairOffer","code":code})).await {
            let mut pulse = time::interval_at(time::Instant::now() + HEARTBEAT, HEARTBEAT);
            let deadline = time::sleep(PAIRING);
            tokio::pin!(deadline);
            loop {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => { close(socket, 4006, "superseded").await; break; }
                    _ = &mut deadline => { close(socket, 4006, "pair timeout").await; break; }
                    _ = pulse.tick() => { if !send(socket,json!({"type":"ping"})).await { break; } }
                    reply = receive(socket) => {
                        let Some(reply) = reply else { break; };
                        match reply["type"].as_str() {
                            Some("pairAccept") if !cancel.is_cancelled() => {
                                tokio::select! {
                                    biased;
                                    _ = cancel.cancelled() => {},
                                    _ = send(socket,json!({"type":"paired","token":token})) => {},
                                };
                                close(socket, 4003, "paired").await;
                                break;
                            }
                            Some("pairReject") => { close(socket,1000,"declined").await; break; }
                            Some("pong") => {}
                            _ => break,
                        }
                    }
                }
            }
        }
        self.update(|active| {
            if active.pairing.as_ref().is_some_and(|pair| pair.id == id) {
                active.pairing = None;
            }
        });
    }

    async fn serve_peer(&self, id: u64, token: &str, hello: &Value, socket: &mut Socket) {
        let cancel = CancellationToken::new();
        let (requests, mut work) = mpsc::channel(16);
        if !self.update_selected(token, |active| {
            let peer = Peer {
                id,
                cancel: cancel.clone(),
                user_agent: field(hello, "userAgent", 512),
                version: field(hello, "extension", 40),
                requests,
            };
            if let Some(previous) = active.peer.replace(peer) {
                previous.cancel.cancel();
            }
        }) {
            return;
        }
        let mut last_pong = time::Instant::now();
        let mut pulse = time::interval_at(last_pong + HEARTBEAT, HEARTBEAT);
        let mut pending = HashMap::<u64, Receipt>::new();
        let mut request_id = 1;
        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => { close(socket, 4002, "replaced").await; break; }
                _ = pulse.tick() => {
                    pending.retain(|_, receiver| !receiver.is_closed());
                    if last_pong.elapsed() >= HEARTBEAT * 3 {
                        close(socket, 1001, "heartbeat timeout").await;
                        break;
                    }
                    if !send(socket,json!({"type":"ping"})).await { break; }
                }
                request = work.recv() => {
                    let Some(request) = request else { break; };
                    pending.retain(|_, receiver| !receiver.is_closed());
                    if request.receipt.is_closed() {
                        continue;
                    }
                    if pending.len() >= 16 {
                        let _ = request.receipt.send(Err("浏览器扩展正忙".into()));
                        continue;
                    }
                    let id = request_id;
                    request_id += 1;
                    pending.insert(id,request.receipt);
                    if !send(socket,json!({"id":id,"op":request.op,"args":request.args})).await { break; }
                }
                reply = receive(socket) => {
                    let Some(reply) = reply else { break; };
                    if reply["type"] == "pong" {
                        last_pong = time::Instant::now();
                    } else if let Some(sender) = reply["id"].as_u64().and_then(|id| pending.remove(&id)) {
                        let _ = sender.send(if reply["ok"] == true { Ok(reply["result"].clone()) }
                            else { Err("浏览器未能执行操作，请检查标签页是否可访问".into()) });
                    }
                }
            }
        }
        cancel.cancel();
        self.update(|active| {
            if active.peer.as_ref().is_some_and(|peer| peer.id == id) {
                active.peer = None;
            }
        });
    }

    fn peer(&self) -> Result<Peer, String> {
        self.active
            .lock()
            .unwrap()
            .peer
            .clone()
            .ok_or_else(|| "浏览器扩展未连接，请先完成配对".into())
    }

    #[cfg(test)]
    async fn list_tabs(&self) -> Result<String, String> {
        Ok(json!({"tabs":self.peer()?.visible_tabs().await?}).to_string())
    }
}

impl Peer {
    async fn request(&self, op: &'static str, args: Value) -> Result<Value, String> {
        let (receipt, receive) = oneshot::channel();
        let timeout = match op {
            "tabs.create" | "tabs.navigate" => Duration::from_secs(35),
            _ => HANDSHAKE,
        };
        if self.cancel.is_cancelled() {
            return Err("浏览器已重新连接，请重新选择标签页".into());
        }
        self.requests
            .try_send(RequestCommand { op, args, receipt })
            .map_err(|_| "浏览器扩展正忙或已断开")?;
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => Err("浏览器已重新连接，请重新选择标签页".into()),
            response = time::timeout(timeout, receive) => response
                .map_err(|_| "浏览器扩展响应超时")?
                .map_err(|_| "浏览器扩展已断开")?,
        }
    }

    async fn visible_tabs(&self) -> Result<Vec<Value>, String> {
        let result = self.request("tabs.list", json!({})).await?;
        let tabs = result.as_array().ok_or("浏览器扩展没有返回标签页列表")?;
        let visible: Vec<_> = tabs.iter().filter_map(|tab| {
            let id = tab["tabId"].as_u64()?;
            let url = url::Url::parse(tab["url"].as_str()?).ok()?;
            if !aiclaw_app_server::browser::web_address(&url) || url.as_str().len() > 2048 {
                return None;
            }
            Some(json!({"tabId":id,"title":field(tab,"title",300),"url":url,"active":tab["active"]==true}))
        }).take(64).collect();
        Ok(visible)
    }
}

fn origin(request: &Request, response: Response) -> Result<Response, ErrorResponse> {
    if request
        .uri()
        .path_and_query()
        .is_some_and(|path| path.as_str() == "/extension")
        && request.headers().get_all("origin").iter().count() == 1
        && request
            .headers()
            .get("origin")
            .is_some_and(|origin| origin.as_bytes() == ORIGIN.as_bytes())
    {
        return Ok(response);
    }
    let mut denied = ErrorResponse::new(None);
    *denied.status_mut() = StatusCode::FORBIDDEN;
    Err(denied)
}

fn random_hex<const SIZE: usize>() -> Option<String> {
    let mut bytes = [0; SIZE];
    getrandom::fill(&mut bytes).ok()?;
    Some(hex::encode(bytes))
}

pub(crate) fn new_token() -> Result<String, String> {
    random_hex::<24>().ok_or_else(|| "无法生成浏览器配对码".into())
}

fn challenge_proof(token: &str, nonce: &str, hello: &Value) -> Option<String> {
    if hello["type"] != "hello" {
        return None;
    }
    let client_nonce = hello["nonce"].as_str()?;
    if client_nonce.len() != 32 || !client_nonce.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let proof = hex::decode(hello["proof"].as_str()?).ok()?;
    let key = hmac::Key::new(hmac::HMAC_SHA256, token.as_bytes());
    hmac::verify(&key, format!("ext:{nonce}").as_bytes(), &proof).ok()?;
    Some(hex::encode(
        hmac::sign(&key, format!("app:{client_nonce}").as_bytes()).as_ref(),
    ))
}

fn field(value: &Value, name: &str, length: usize) -> String {
    value[name]
        .as_str()
        .unwrap_or_default()
        .chars()
        .filter(|ch| !ch.is_control())
        .take(length)
        .collect()
}

fn browser_name(agent: &str) -> &str {
    if agent.contains("Edg/") {
        "Microsoft Edge"
    } else if agent.contains("Chrome/") {
        "Chrome"
    } else {
        "Chromium"
    }
}

async fn receive(socket: &mut Socket) -> Option<Value> {
    while let Some(frame) = socket.next().await {
        match frame.ok()? {
            Message::Text(text) => return serde_json::from_str(&text).ok(),
            Message::Ping(_) | Message::Pong(_) => {}
            _ => return None,
        }
    }
    None
}

async fn send(socket: &mut Socket, value: Value) -> bool {
    time::timeout(HANDSHAKE, socket.send(Message::text(value.to_string())))
        .await
        .is_ok_and(|result| result.is_ok())
}

async fn close(socket: &mut Socket, code: u16, reason: &'static str) {
    let _ = time::timeout(
        Duration::from_secs(2),
        socket.send(Message::Close(Some(CloseFrame {
            code: CloseCode::from(code),
            reason: reason.into(),
        }))),
    )
    .await;
}

#[cfg(test)]
mod tests;
