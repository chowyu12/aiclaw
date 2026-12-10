use std::{
    collections::{BTreeMap, HashSet, VecDeque},
    time::Duration,
};

use base64::prelude::*;
use futures_util::{SinkExt, StreamExt, stream::FuturesUnordered};
use reqwest::{Client, Url};
use rusqlite::{Connection, params};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::time;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

use super::{
    ERROR, Route, Store, Values, account, bindings, lookup, settings, socket,
    workers::{self, Bot as _},
};
use crate::runtime::{Notify, Runtime};

const GATEWAY: &str = "https://api.dingtalk.com/v1.0/gateway/connections/open";
const TOPIC: &str = "/v1.0/im/bot/messages/get";
const CONCURRENT: usize = 4;
const BACKLOG: usize = 32;
const RECEIPTS: i64 = 4096;

#[derive(Clone, PartialEq)]
struct Bot {
    plugin: String,
    connection: String,
    name: String,
    id: String,
    secret: String,
}

impl workers::Bot for Bot {
    const CHANNEL: &'static str = "dingtalk";
    const NAME: &'static str = "钉钉";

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
            .value(&store.0, "client_id")
            .filter(|value| !value.is_empty())
        else {
            return Ok(None);
        };
        let Some(secret) = config
            .value(&store.0, "client_secret")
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

impl Bot {
    fn current(&self, store: &Store, db: &Connection) -> Result<bool, String> {
        Ok(Self::load(store, db, &self.connection)?.is_some_and(|bot| {
            bot.plugin == self.plugin && bot.id == self.id && bot.secret == self.secret
        }))
    }

    fn route(&self, store: &Store, external: &str) -> Result<Option<Route>, String> {
        let Some(db) = store.open(false)? else {
            return Ok(None);
        };
        let tx = db.unchecked_transaction().map_err(|_| ERROR)?;
        if !self.current(store, &tx)? {
            return Ok(None);
        }
        bindings::read_route(&tx, &self.plugin, Self::CHANNEL, &self.connection, external)
    }

    fn record(&self, store: &Store, message: &Inbound, room: bool) -> Result<Admission, String> {
        let account = digest(&self.id);
        store.write(|db| {
            if !self.current(store, db)? { return Ok(Admission::Busy); }
            let claimed = db.execute(
                "INSERT OR IGNORE INTO rust_channel_receipts(connection_id,channel_id,account_key,event_key)
                 VALUES (?1,?2,?3,?4)",
                params![self.connection, Self::CHANNEL, account, message.event],
            ).map_err(|_| ERROR)?;
            if claimed == 0 { return Ok(Admission::Ignore); }
            let route = bindings::observe_binding(db, &self.plugin, Self::CHANNEL, &self.connection,
                &message.external, &message.display)?;
            if route.is_some() && !room {
                db.execute("DELETE FROM rust_channel_receipts WHERE connection_id=?1 AND channel_id=?2
                    AND account_key=?3 AND event_key=?4",
                    params![self.connection, Self::CHANNEL, account, message.event]).map_err(|_| ERROR)?;
                return Ok(Admission::Busy);
            }
            db.execute("DELETE FROM rust_channel_receipts WHERE connection_id=?1 AND channel_id=?2 AND id <= (
                SELECT id FROM rust_channel_receipts WHERE connection_id=?1 AND channel_id=?2
                ORDER BY id DESC LIMIT 1 OFFSET ?3)", params![self.connection, Self::CHANNEL, RECEIPTS])
                .map_err(|_| ERROR)?;
            Ok(if route.is_some() { Admission::Queued } else { Admission::Ignore })
        })
    }
}

enum Admission {
    Queued,
    Ignore,
    Busy,
}

#[derive(Deserialize)]
struct Gateway {
    endpoint: String,
    ticket: String,
}

#[derive(Deserialize)]
struct Frame {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default)]
    data: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Callback {
    msg_id: String,
    msgtype: String,
    conversation_id: String,
    conversation_type: String,
    conversation_title: Option<String>,
    sender_id: String,
    sender_nick: Option<String>,
    #[serde(default)]
    is_in_at_list: bool,
    session_webhook: String,
    #[serde(default)]
    session_webhook_expired_time: i64,
    text: Option<Content>,
}

#[derive(Deserialize)]
struct Content {
    content: String,
}

struct Inbound {
    event: String,
    external: String,
    display: String,
    text: String,
    webhook: Url,
    expires: i64,
}

impl Callback {
    fn normalize(self) -> Option<Inbound> {
        let text = self.text.as_ref()?.content.trim();
        if self.msgtype != "text"
            || text.is_empty()
            || !identifier(&self.msg_id)
            || !identifier(&self.conversation_id)
            || !identifier(&self.sender_id)
            || !matches!(self.conversation_type.as_str(), "1" | "2")
            || (self.conversation_type == "2" && !self.is_in_at_list)
        {
            return None;
        }
        let webhook = service_url(&self.session_webhook, "https").ok()?;
        let display = self
            .conversation_title
            .filter(|title| !title.trim().is_empty())
            .or(self.sender_nick)
            .unwrap_or_default()
            .chars()
            .filter(|ch| !ch.is_control())
            .take(200)
            .collect();
        Some(Inbound {
            event: digest(&self.msg_id),
            external: self.conversation_id,
            display,
            text: text.chars().take(20_000).collect(),
            webhook,
            expires: self.session_webhook_expired_time,
        })
    }
}

fn identifier(text: &str) -> bool {
    !text.is_empty() && text.len() <= 512 && !text.chars().any(char::is_control)
}

fn digest(input: &str) -> String {
    BASE64_URL_SAFE_NO_PAD.encode(Sha256::digest(input.as_bytes()))
}

fn service_url(raw: &str, scheme: &str) -> Result<Url, &'static str> {
    let url = Url::parse(raw).map_err(|_| "钉钉返回了无效地址")?;
    let host = url.host_str().ok_or("钉钉返回了无效地址")?;
    let valid_target = match scheme {
        "https" => host == "oapi.dingtalk.com" && url.path() == "/robot/sendBySession",
        "wss" => host.ends_with(".dingtalk.com") && host != ".dingtalk.com",
        _ => false,
    };
    if !valid_target
        || url.scheme() != scheme
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err("钉钉返回了无效地址");
    }
    Ok(url)
}

impl Store {
    pub(crate) async fn run_dingtalk(&self, runtime: Runtime, notify: Notify) {
        self.run_dingtalk_at(runtime, notify, GATEWAY, None).await;
    }

    async fn run_dingtalk_at(
        &self,
        runtime: Runtime,
        notify: Notify,
        gateway: &str,
        fixture: Option<&str>,
    ) {
        let Ok(client) = workers::http_client()
            .timeout(Duration::from_secs(15))
            .build()
        else {
            return;
        };
        self.run_channel_workers(move |bot: Bot, stop| {
            let transport = Transport {
                store: self.clone(),
                runtime: runtime.clone(),
                notify: notify.clone(),
                client: client.clone(),
                gateway: gateway.into(),
                fixture: fixture.map(str::to_owned),
                stop,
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
    gateway: String,
    fixture: Option<String>,
    stop: CancellationToken,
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
            let result = self.connect(bot).await;
            let error = match result {
                Ok(mut stream) => {
                    failures = 0;
                    self.store.report_worker(bot, "running", 0, "");
                    self.serve(bot, &mut stream).await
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

    async fn connect(&self, bot: &Bot) -> Result<socket::Socket, String> {
        let gateway = Url::parse(&self.gateway).map_err(|_| "钉钉网关地址无效")?;
        let details: Gateway = self
            .post(
                &self.stop,
                gateway,
                json!({
                    "clientId":bot.id,"clientSecret":bot.secret,"ua":"AIClaw",
                    "subscriptions":[{"type":"CALLBACK","topic":TOPIC}]
                }),
            )
            .await?;
        if details.ticket.is_empty() || details.ticket.len() > 4096 {
            return Err("钉钉返回的连接票据无效".into());
        }
        let target = service_url(&details.endpoint, "wss")?;
        let mut target = if let Some(base) = &self.fixture {
            let mut local = Url::parse(&base.replacen("http://", "ws://", 1))
                .map_err(|_| "测试连接地址无效")?;
            local.set_path(target.path());
            local.set_query(target.query());
            local
        } else {
            target
        };
        let pairs: Vec<_> = target
            .query_pairs()
            .filter(|(key, _)| key != "ticket")
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect();
        target
            .query_pairs_mut()
            .clear()
            .extend_pairs(pairs)
            .append_pair("ticket", &details.ticket);
        tokio::select! {
            biased;
            _ = self.stop.cancelled() => Err("钉钉连接已停止".into()),
            result = socket::connect(target.as_str()) => result.map_err(str::to_owned),
        }
    }

    async fn serve(&self, bot: &Bot, stream: &mut socket::Socket) -> String {
        let stop = self.stop.child_token();
        let mut active = HashSet::new();
        let mut pending = VecDeque::<Inbound>::new();
        let mut deliveries = FuturesUnordered::new();
        let deadline = time::sleep(Duration::from_secs(125));
        tokio::pin!(deadline);
        let reason = loop {
            while active.len() < CONCURRENT {
                let Some(index) = pending
                    .iter()
                    .position(|msg| !active.contains(&msg.external))
                else {
                    break;
                };
                let message = pending.remove(index).expect("queued message");
                active.insert(message.external.clone());
                let stop = &stop;
                deliveries.push(async move {
                    if let Err(error) = self.deliver(bot, stop, &message).await
                        && !stop.is_cancelled()
                    {
                        self.store.report_worker(bot, "running", 0, &error);
                    }
                    message.external
                });
            }
            tokio::select! {
                biased;
                _ = stop.cancelled() => break "钉钉连接已停止",
                Some(external) = deliveries.next(), if !deliveries.is_empty() => { active.remove(&external); }
                _ = &mut deadline => break "钉钉连接读取超时",
                event = stream.next() => {
                    deadline.as_mut().reset(time::Instant::now() + Duration::from_secs(125));
                    let frame = match event {
                        Some(Ok(Message::Text(frame))) => serde_json::from_str::<Frame>(&frame),
                        Some(Ok(Message::Binary(frame))) => serde_json::from_slice::<Frame>(&frame),
                        Some(Ok(Message::Ping(_))) => {
                            // Tungstenite has queued the Pong; flush it before waiting for more frames.
                            let flush = tokio::select! {
                                biased;
                                _ = stop.cancelled() => break "钉钉连接已停止",
                                result = time::timeout(Duration::from_secs(5), stream.flush()) => result,
                            };
                            if !matches!(flush, Ok(Ok(()))) {
                                break "无法回应钉钉连接心跳";
                            }
                            continue;
                        }
                        Some(Ok(Message::Pong(_))) => continue,
                        _ => break "钉钉 Stream 连接已断开",
                    };
                    let Ok(frame) = frame else { continue; };
                    let topic = frame.headers.get("topic").map(String::as_str);
                    if frame.kind == "SYSTEM" && topic == Some("disconnect") {
                        break "钉钉要求重新连接";
                    }
                    let Some(id) = frame.headers.get("messageId").filter(|id| identifier(id)) else { continue; };
                    let (code, message, data) = match (frame.kind.as_str(), topic) {
                        ("SYSTEM", Some("ping")) => (200,"ok",frame.data.as_str()),
                        ("CALLBACK", Some(TOPIC)) => match serde_json::from_str::<Callback>(&frame.data) {
                            Ok(callback) => match callback.normalize() {
                                Some(inbound) => match bot.record(&self.store, &inbound, pending.len() < BACKLOG) {
                                    Ok(Admission::Queued) => { pending.push_back(inbound); (200,"ok","") }
                                    Ok(Admission::Ignore) => (200,"ok",""),
                                    Ok(Admission::Busy) => (503,"assistant busy",""),
                                    Err(_) => (503,"assistant unavailable",""),
                                },
                                None => (200,"ok",""),
                            },
                            Err(_) => (400,"invalid callback",""),
                        },
                        _ => (200,"ok",""),
                    };
                    let ack = json!({"code":code,"headers":{"messageId":id,"contentType":"application/json"},"message":message,"data":data});
                    let write = tokio::select! {
                        biased;
                        _ = stop.cancelled() => break "钉钉连接已停止",
                        result = time::timeout(Duration::from_secs(5), stream.send(Message::text(ack.to_string()))) => result,
                    };
                    if !matches!(write, Ok(Ok(()))) { break "无法确认钉钉 Stream 事件"; }
                }
            }
        };
        stop.cancel();
        while deliveries.next().await.is_some() {}
        reason.into()
    }

    async fn deliver(
        &self,
        bot: &Bot,
        stop: &CancellationToken,
        message: &Inbound,
    ) -> Result<(), String> {
        let Some(mut route) = bot.route(&self.store, &message.external)? else {
            return Ok(());
        };
        let Some(reply) = self
            .runtime
            .channel_reply(
                &self.store,
                &mut route,
                &message.text,
                &message.event,
                Default::default(),
                stop,
                self.notify.clone(),
            )
            .await?
        else {
            return Ok(());
        };
        let chars: Vec<_> = reply.chars().take(16_000).collect();
        let endpoint = match &self.fixture {
            Some(base) => Url::parse(&format!("{base}/robot/sendBySession"))
                .map_err(|_| "测试回复地址无效")?,
            None => message.webhook.clone(),
        };
        for chunk in chars.chunks(4000) {
            if stop.is_cancelled()
                || bot.route(&self.store, &message.external)?.as_ref() != Some(&route)
            {
                break;
            }
            if message.expires > 0 && chrono::Utc::now().timestamp_millis() >= message.expires {
                return Err("钉钉回复地址已过期".into());
            }
            let text: String = chunk.iter().collect();
            let reply: Value = self
                .post(
                    stop,
                    endpoint.clone(),
                    json!({"msgtype":"text","text":{"content":text}}),
                )
                .await?;
            if reply["errcode"].as_i64() != Some(0) {
                return Err("钉钉拒绝了回复".into());
            }
        }
        Ok(())
    }

    async fn post<T: DeserializeOwned>(
        &self,
        stop: &CancellationToken,
        url: Url,
        body: Value,
    ) -> Result<T, String> {
        let request = async {
            let mut response = self
                .client
                .post(url)
                .json(&body)
                .send()
                .await
                .map_err(|_| "无法连接钉钉消息服务")?;
            if response.status() != reqwest::StatusCode::OK {
                return Err(format!(
                    "钉钉消息服务返回 HTTP {}",
                    response.status().as_u16()
                ));
            }
            let mut bytes = Vec::new();
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(|_| "无法读取钉钉消息服务响应")?
            {
                if bytes.len() + chunk.len() > socket::FRAME_LIMIT {
                    return Err("钉钉消息服务响应过大".into());
                }
                bytes.extend_from_slice(&chunk);
            }
            serde_json::from_slice(&bytes).map_err(|_| "钉钉消息服务响应格式无效".into())
        };
        tokio::select! {
            biased;
            _ = stop.cancelled() => Err("钉钉连接已停止".into()),
            result = request => result,
        }
    }
}

#[cfg(test)]
mod tests;
