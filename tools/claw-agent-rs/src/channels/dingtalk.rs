use std::{collections::BTreeMap, time::Duration};

use futures_util::{SinkExt, StreamExt, stream::FuturesUnordered};
use reqwest::{Client, Url};
use rusqlite::Connection;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tokio::time;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

use super::{
    ERROR, Store, Values, account, lookup, settings, socket,
    stream_inbox::{self, Admission, Inbox, digest},
    workers,
};
use crate::runtime::{Notify, Runtime};

const GATEWAY: &str = "https://api.dingtalk.com/v1.0/gateway/connections/open";
const TOPIC: &str = "/v1.0/im/bot/messages/get";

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
        let Ok(client) = socket::client().timeout(Duration::from_secs(15)).build() else {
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
            result = socket::connect(&self.client, target) => result.map_err(str::to_owned),
        }
    }

    async fn serve(&self, bot: &Bot, stream: &mut socket::Socket) -> String {
        let stop = self.stop.child_token();
        let mut inbox = Inbox::<Inbound>::default();
        let mut deliveries = FuturesUnordered::new();
        let deadline = time::sleep(Duration::from_secs(125));
        tokio::pin!(deadline);
        let reason = loop {
            while let Some((external, message)) = inbox.next() {
                let stop = &stop;
                deliveries.push(async move {
                    if let Err(error) = self.deliver(bot, stop, &message).await
                        && !stop.is_cancelled()
                    {
                        self.store.report_worker(bot, "running", 0, &error);
                    }
                    external
                });
            }
            tokio::select! {
                biased;
                _ = stop.cancelled() => break "钉钉连接已停止",
                Some(external) = deliveries.next(), if !deliveries.is_empty() => { inbox.complete(&external); }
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
                                Some(inbound) => match stream_inbox::record(&self.store, bot, &inbound.event, &inbound.external, &inbound.display, inbox.has_room()) {
                                    Ok(Admission::Queued) => { inbox.push(inbound.external.clone(), inbound); (200,"ok","") }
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
        let Some(mut route) = stream_inbox::route(&self.store, bot, &message.external)? else {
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
                || stream_inbox::route(&self.store, bot, &message.external)?.as_ref()
                    != Some(&route)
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
