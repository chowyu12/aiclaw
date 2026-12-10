mod wire;

use std::time::Duration;

use futures_util::{SinkExt, StreamExt, stream::FuturesUnordered};
use prost::Message as _;
use reqwest::{Client, RequestBuilder, Url};
use rusqlite::Connection;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    sync::Mutex,
    time::{self, Instant},
};
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

use super::{
    ERROR, Store, Values, account, lookup, settings, socket,
    stream_inbox::{self, Admission, Inbox, digest},
    workers,
};
use crate::runtime::{Notify, Runtime};
use wire::{Fragments, Frame};

const API: &str = "https://open.feishu.cn";
const EVENT: &str = "im.message.receive_v1";
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_PING: Duration = Duration::from_secs(120);

#[derive(Clone, PartialEq)]
struct Bot {
    plugin: String,
    connection: String,
    name: String,
    id: String,
    secret: String,
}

impl workers::Bot for Bot {
    const CHANNEL: &'static str = "feishu";
    const NAME: &'static str = "飞书";

    fn load(store: &Store, db: &Connection, connection: &str) -> Result<Option<Self>, String> {
        let Some(account) = account(db, connection)? else {
            return Ok(None);
        };
        let Some(plugin) = lookup(db, &account.owner)? else {
            return Ok(None);
        };
        if !plugin.enabled || plugin.bundle.channel() != Self::CHANNEL {
            return Ok(None);
        }
        let definitions = settings::definitions(&plugin.bundle.manifest)?;
        let config =
            Values::read_scope(db, &plugin.uuid, connection, &definitions).map_err(|_| ERROR)?;
        let Some(id) = config
            .value(&store.0, "app_id")
            .filter(|value| !value.is_empty())
        else {
            return Ok(None);
        };
        let Some(secret) = config
            .value(&store.0, "app_secret")
            .filter(|value| !value.is_empty())
        else {
            return Ok(None);
        };
        Ok(Some(Self {
            plugin: plugin.uuid,
            connection: account.uuid,
            name: account.name,
            id,
            secret,
        }))
    }

    fn identity(&self) -> String {
        self.id.clone()
    }
    fn connection(&self) -> &str {
        &self.connection
    }
    fn plugin(&self) -> &str {
        &self.plugin
    }
    fn name(&self) -> &str {
        &self.name
    }
}

#[derive(Deserialize)]
struct Endpoint {
    #[serde(rename = "URL")]
    url: String,
    #[serde(rename = "ClientConfig")]
    client_config: Option<PingConfig>,
}

#[derive(Deserialize)]
struct PingConfig {
    #[serde(rename = "PingInterval")]
    ping_interval: Option<u64>,
}

impl PingConfig {
    fn interval(self) -> Option<Duration> {
        self.ping_interval
            .filter(|seconds| (1..=3600).contains(seconds))
            .map(Duration::from_secs)
    }
}

struct TenantToken {
    value: String,
    refresh_at: Instant,
}

struct Session {
    socket: socket::Socket,
    bot_id: String,
    service: i32,
    ping: Duration,
}

struct Inbound {
    id: String,
    external: String,
    in_thread: bool,
    text: String,
}

impl Inbound {
    fn read(payload: &[u8], bot_id: &str) -> Result<Option<Self>, ()> {
        let event: Value = serde_json::from_slice(payload).map_err(|_| ())?;
        if event["header"]["event_type"] != EVENT {
            return Ok(None);
        }
        let body = &event["event"];
        let message = &body["message"];
        if body["sender"]["sender_type"] != "user" || message["message_type"] != "text" {
            return Ok(None);
        }
        let Some(id) = identifier(&message["message_id"]) else {
            return Ok(None);
        };
        let Some(chat) = identifier(&message["chat_id"]) else {
            return Ok(None);
        };
        let content: Value =
            serde_json::from_str(message["content"].as_str().ok_or(())?).map_err(|_| ())?;
        let Some(original) = content["text"].as_str() else {
            return Ok(None);
        };
        let mut text = original.to_owned();
        match message["chat_type"].as_str() {
            Some("p2p") => {}
            Some("group") => {
                let mut mentioned = false;
                for mention in message["mentions"].as_array().into_iter().flatten() {
                    if mention["id"]["open_id"] == bot_id
                        && let Some(key) = identifier(&mention["key"])
                    {
                        mentioned = true;
                        text = text.replace(key, "");
                    }
                }
                if !mentioned {
                    return Ok(None);
                }
            }
            _ => return Ok(None),
        }
        let text: String = text.trim().chars().take(20_000).collect();
        if text.is_empty() {
            return Ok(None);
        }
        let thread = identifier(&message["thread_id"]);
        let external = if let Some(thread) = thread {
            format!("{chat}/{thread}")
        } else {
            chat.into()
        };
        Ok(Some(Self {
            id: id.into(),
            external,
            in_thread: thread.is_some(),
            text,
        }))
    }
}

fn identifier(value: &Value) -> Option<&str> {
    value.as_str().filter(|value| {
        !value.is_empty() && value.len() <= 512 && !value.chars().any(char::is_control)
    })
}

fn endpoint(raw: &str) -> Result<Url, String> {
    let url = Url::parse(raw).map_err(|_| "飞书返回了无效地址")?;
    if url.scheme() != "wss"
        || url.port().is_some()
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || url
            .host_str()
            .is_none_or(|host| !host.ends_with(".feishu.cn") && !host.ends_with(".larksuite.com"))
    {
        return Err("飞书返回了无效地址".into());
    }
    Ok(url)
}

impl Store {
    pub(crate) async fn run_feishu(&self, runtime: Runtime, notify: Notify) {
        self.run_feishu_at(runtime, notify, API, None).await;
    }

    async fn run_feishu_at(
        &self,
        runtime: Runtime,
        notify: Notify,
        base: &str,
        fixture: Option<&str>,
    ) {
        let Ok(client) = socket::client().timeout(Duration::from_secs(15)).build() else {
            return;
        };
        self.run_channel_workers(move |bot: Bot, stop| {
            let transport = Transport {
                store: self.clone(),
                runtime: runtime.clone(),
                notify: notify.clone(),
                client: client.clone(),
                base: base.into(),
                fixture: fixture.map(str::to_owned),
                stop,
                token: Mutex::new(None),
            };
            async move { transport.run(&bot).await }
        })
        .await;
    }
}

struct Transport {
    store: Store,
    runtime: Runtime,
    notify: Notify,
    client: Client,
    base: String,
    fixture: Option<String>,
    stop: CancellationToken,
    token: Mutex<Option<TenantToken>>,
}

impl Transport {
    async fn run(&self, bot: &Bot) {
        let mut failures = 0u32;
        while !self.stop.is_cancelled() {
            self.store.report_worker(
                bot,
                if failures == 0 {
                    "starting"
                } else {
                    "retrying"
                },
                failures,
                "",
            );
            let error = match self.connect(bot).await {
                Ok(session) => {
                    failures = 0;
                    self.store.report_worker(bot, "running", 0, "");
                    self.serve(bot, session).await
                }
                Err(error) => error,
            };
            if self.stop.is_cancelled() {
                break;
            }
            failures = failures.saturating_add(1);
            self.store.report_worker(bot, "retrying", failures, &error);
            let delay = Duration::from_secs((3_u64 << failures.saturating_sub(1).min(4)).min(60));
            tokio::select! { _ = self.stop.cancelled() => break, _ = time::sleep(delay) => {} }
        }
    }

    async fn connect(&self, bot: &Bot) -> Result<Session, String> {
        let token = self.access_token(bot, &self.stop).await?;
        let info = self
            .request(
                &self.stop,
                self.client
                    .get(format!("{}/open-apis/bot/v3/info", self.base))
                    .bearer_auth(token),
            )
            .await;
        if info.is_err() {
            *self.token.lock().await = None;
        }
        let info = info?;
        let bot_id = identifier(&info["bot"]["open_id"])
            .ok_or("飞书机器人信息不可用")?
            .to_owned();
        let details = self
            .request(
                &self.stop,
                self.client
                    .post(format!("{}/callback/ws/endpoint", self.base))
                    .header("locale", "zh")
                    .header(reqwest::header::USER_AGENT, "AIClaw")
                    .json(&json!({"AppID":bot.id,"AppSecret":bot.secret})),
            )
            .await?;
        let details: Endpoint =
            serde_json::from_value(details["data"].clone()).map_err(|_| "飞书连接信息无效")?;
        let mut target = endpoint(&details.url)?;
        let service = target
            .query_pairs()
            .find(|(key, _)| key == "service_id")
            .map(|(_, value)| value.parse::<i32>())
            .transpose()
            .map_err(|_| "飞书连接服务标识无效")?
            .unwrap_or_default();
        if let Some(base) = &self.fixture {
            let mut local =
                Url::parse(&base.replacen("http://", "ws://", 1)).map_err(|_| "测试地址无效")?;
            local.set_path(target.path());
            local.set_query(target.query());
            target = local;
        }
        let socket = tokio::select! {
            biased;
            _ = self.stop.cancelled() => return Err("飞书连接已停止".into()),
            result = socket::connect(&self.client, target) => result?,
        };
        let ping = details
            .client_config
            .and_then(PingConfig::interval)
            .unwrap_or(DEFAULT_PING);
        Ok(Session {
            socket,
            bot_id,
            service,
            ping,
        })
    }

    async fn access_token(&self, bot: &Bot, stop: &CancellationToken) -> Result<String, String> {
        let mut cache = tokio::select! {
            biased;
            _ = stop.cancelled() => return Err("飞书连接已停止".into()),
            cache = self.token.lock() => cache,
        };
        if let Some(token) = cache
            .as_ref()
            .filter(|token| token.refresh_at > Instant::now())
        {
            return Ok(token.value.clone());
        }
        let result = self
            .request(
                stop,
                self.client
                    .post(format!(
                        "{}/open-apis/auth/v3/tenant_access_token/internal",
                        self.base
                    ))
                    .json(&json!({"app_id":bot.id,"app_secret":bot.secret})),
            )
            .await?;
        let value = result["tenant_access_token"]
            .as_str()
            .filter(|value| {
                !value.is_empty()
                    && value.len() <= 8192
                    && reqwest::header::HeaderValue::from_str(value).is_ok()
            })
            .ok_or("飞书没有返回有效的租户令牌")?
            .to_owned();
        let expires = result["expire"]
            .as_u64()
            .filter(|seconds| *seconds > 0 && *seconds <= 86400)
            .ok_or("飞书租户令牌有效期无效")?;
        let refresh_at = Instant::now() + Duration::from_secs(expires.saturating_sub(60));
        *cache = Some(TenantToken {
            value: value.clone(),
            refresh_at,
        });
        Ok(value)
    }

    async fn serve(&self, bot: &Bot, mut session: Session) -> String {
        let stop = self.stop.child_token();
        let mut inbox = Inbox::<Inbound>::default();
        let mut fragments = Fragments::default();
        let mut deliveries = FuturesUnordered::new();
        let heartbeat = time::sleep(Duration::ZERO);
        let deadline = time::sleep(pong_wait(session.ping));
        tokio::pin!(heartbeat, deadline);
        let error = loop {
            while let Some((room, message)) = inbox.next() {
                let stop = &stop;
                deliveries.push(async move {
                    if let Err(error) = self.deliver(bot, stop, &message).await
                        && !stop.is_cancelled()
                    {
                        self.store.report_worker(bot, "running", 0, &error);
                    }
                    room
                });
            }
            tokio::select! {
                biased;
                _ = stop.cancelled() => break "飞书连接已停止",
                Some(room) = deliveries.next(), if !deliveries.is_empty() => inbox.complete(&room),
                _ = &mut deadline => break "飞书长连接读取超时",
                _ = &mut heartbeat => {
                    if !write_frame(&mut session.socket,&stop,Frame::ping(session.service)).await {
                        break "无法发送飞书心跳";
                    }
                    heartbeat.as_mut().reset(Instant::now()+session.ping);
                }
                event = session.socket.next() => {
                    deadline.as_mut().reset(Instant::now()+pong_wait(session.ping));
                    let bytes = match event {
                        Some(Ok(Message::Binary(bytes))) => bytes,
                        Some(Ok(Message::Ping(_))) => {
                            let flush = tokio::select! {
                                biased;
                                _ = stop.cancelled() => break "飞书连接已停止",
                                result = time::timeout(WRITE_TIMEOUT,session.socket.flush()) => result,
                            };
                            if !matches!(flush, Ok(Ok(()))) {
                                break "无法确认飞书 WebSocket 心跳";
                            }
                            continue;
                        }
                        Some(Ok(Message::Pong(_) | Message::Text(_))) => continue,
                        _ => break "飞书长连接已断开",
                    };
                    let Ok(mut frame) = Frame::decode(bytes) else { continue; };
                    match (frame.method, frame.header("type")) {
                        (0,Some("pong")) => {
                            if let Some(interval) = frame.payload.as_deref()
                                .and_then(|payload| serde_json::from_slice::<PingConfig>(payload).ok())
                                .and_then(PingConfig::interval)
                                .filter(|interval| *interval != session.ping)
                            {
                                session.ping = interval;
                                heartbeat.as_mut().reset(Instant::now()+interval);
                                deadline.as_mut().reset(Instant::now()+pong_wait(interval));
                            }
                        }
                        (1,Some("event")) => {
                            let started = std::time::Instant::now();
                            let code = match fragments.assemble(&mut frame) {
                                Ok(None) => continue,
                                Ok(Some(payload)) => match Inbound::read(&payload,&session.bot_id) {
                                    Ok(Some(message)) => {
                                        let event = digest(&message.id);
                                        match stream_inbox::record(&self.store, bot, &event, &message.external, "", inbox.has_room()) {
                                            Ok(Admission::Queued) => { inbox.push(message.external.clone(), message); 200 }
                                            Ok(Admission::Ignore) => 200,
                                            Ok(Admission::Busy) | Err(_) => 500,
                                        }
                                    }
                                    Ok(None) => 200,
                                    Err(()) => 500,
                                },
                                Err(()) => 500,
                            };
                            if !write_frame(&mut session.socket,&stop,frame.ack(code,started)).await {
                                break "无法确认飞书事件";
                            }
                        }
                        _ => {}
                    }
                }
            }
        };
        stop.cancel();
        while deliveries.next().await.is_some() {}
        error.into()
    }

    async fn deliver(
        &self,
        bot: &Bot,
        stop: &CancellationToken,
        message: &Inbound,
    ) -> Result<(), String> {
        let Some(mut route) = stream_inbox::route(&self.store, bot, &message.external)? else {
            return Ok(());
        };
        let event = digest(&message.id);
        let Some(reply) = self
            .runtime
            .channel_reply(
                &self.store,
                &mut route,
                &message.text,
                &event,
                Default::default(),
                stop,
                self.notify.clone(),
            )
            .await?
        else {
            return Ok(());
        };
        let mut target = Url::parse(&format!("{}/open-apis/im/v1/messages", self.base))
            .map_err(|_| "飞书回复地址无效")?;
        {
            let mut path = target.path_segments_mut().map_err(|_| "飞书回复地址无效")?;
            path.push(&message.id).push("reply");
        }
        let chars: Vec<_> = reply.chars().take(16_000).collect();
        for chunk in chars.chunks(4000) {
            let token = self.access_token(bot, stop).await?;
            if stop.is_cancelled()
                || stream_inbox::route(&self.store, bot, &message.external)?.as_ref()
                    != Some(&route)
            {
                break;
            }
            let text: String = chunk.iter().collect();
            let mut body = json!({"msg_type":"text","content":json!({"text":text}).to_string()});
            if message.in_thread {
                body["reply_in_thread"] = json!(true);
            }
            let result = self
                .request(
                    stop,
                    self.client
                        .post(target.clone())
                        .bearer_auth(token)
                        .json(&body),
                )
                .await;
            // Reacquire a token after an ambiguous or rejected reply. Never retry
            // the send automatically, because the remote side may have accepted it.
            if result.is_err() {
                *self.token.lock().await = None;
            }
            result?;
        }
        Ok(())
    }

    async fn request(
        &self,
        stop: &CancellationToken,
        request: RequestBuilder,
    ) -> Result<Value, String> {
        let run = async {
            let mut response = request.send().await.map_err(|_| "无法连接飞书消息服务")?;
            if response.status() != reqwest::StatusCode::OK {
                return Err(format!(
                    "飞书消息服务返回 HTTP {}",
                    response.status().as_u16()
                ));
            }
            let mut bytes = Vec::new();
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(|_| "无法读取飞书消息服务响应")?
            {
                if bytes.len() + chunk.len() > socket::FRAME_LIMIT {
                    return Err("飞书消息服务响应过大".into());
                }
                bytes.extend_from_slice(&chunk);
            }
            let envelope: Value =
                serde_json::from_slice(&bytes).map_err(|_| "飞书消息服务响应格式无效")?;
            match envelope["code"].as_i64() {
                Some(0) => Ok(envelope),
                Some(code) => Err(format!("飞书拒绝了请求（{code}）")),
                None => Err("飞书消息服务响应格式无效".into()),
            }
        };
        tokio::select! {
            biased;
            _ = stop.cancelled() => Err("飞书连接已停止".into()),
            result = run => result,
        }
    }
}

async fn write_frame(socket: &mut socket::Socket, stop: &CancellationToken, frame: Frame) -> bool {
    tokio::select! {
        biased;
        _ = stop.cancelled() => false,
        result = time::timeout(WRITE_TIMEOUT,socket.send(Message::binary(frame.encode_to_vec()))) => matches!(result, Ok(Ok(()))),
    }
}

fn pong_wait(ping: Duration) -> Duration {
    ping * 2 + Duration::from_secs(5)
}

#[cfg(test)]
mod tests;
