use std::{collections::HashMap, time::Duration};

use futures_util::{SinkExt, StreamExt, stream::FuturesUnordered};
use reqwest::Url;
use rusqlite::Connection;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    sync::{mpsc, oneshot, watch},
    time,
};
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

use super::{
    ERROR, Store, Values, account, lookup, settings, socket,
    stream_inbox::{self, Admission, Inbox, digest},
    workers,
};
use crate::runtime::{Notify, Runtime};

mod media;

const ENDPOINT: &str = "wss://openws.work.weixin.qq.com";
const SUBSCRIBE: &str = "aibot_subscribe";
const CALLBACK: &str = "aibot_msg_callback";
const RESPOND: &str = "aibot_respond_msg";
const HEARTBEAT: Duration = Duration::from_secs(30);
const ACK_TIMEOUT: Duration = Duration::from_secs(8);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const STREAM_PACE: Duration = Duration::from_millis(350);
const STREAM_PLACEHOLDER_DELAY: Duration = Duration::from_secs(1);
const STREAM_PLACEHOLDER: &str = "正在处理…";
const STREAM_LIMIT: usize = 20 * 1024;

#[derive(Clone, PartialEq)]
struct Bot {
    plugin: String,
    connection: String,
    name: String,
    id: String,
    secret: String,
}

impl workers::Bot for Bot {
    const CHANNEL: &'static str = "wecom";
    const NAME: &'static str = "企业微信";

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
            .value(&store.0, "bot_id")
            .filter(|value| !value.is_empty())
        else {
            return Ok(None);
        };
        let Some(secret) = config
            .value(&store.0, "bot_secret")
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
struct Frame {
    #[serde(default)]
    cmd: String,
    headers: Headers,
    #[serde(default)]
    body: Value,
    #[serde(default)]
    errcode: i32,
}

#[derive(Deserialize)]
struct Headers {
    req_id: String,
}

impl Frame {
    fn read(msg: Message) -> Option<Self> {
        match msg {
            Message::Text(text) => serde_json::from_str(&text).ok(),
            Message::Binary(data) => serde_json::from_slice(&data).ok(),
            _ => None,
        }
    }
}

struct Inbound {
    external: String,
    display: String,
    id: String,
    request: String,
    text: String,
    media: Vec<media::Media>,
}

impl Inbound {
    fn read(frame: Frame, bot: &Bot) -> Option<Self> {
        let body = frame.body;
        if body["aibotid"]
            .as_str()
            .is_some_and(|id| !id.is_empty() && id != bot.id)
        {
            return None;
        }
        let sender = identifier(&body["from"]["userid"])?;
        let chat = identifier(&body["chatid"]);
        let id = identifier(&body["msgid"])
            .unwrap_or(&frame.headers.req_id)
            .to_owned();
        if !valid_id(&frame.headers.req_id) {
            return None;
        }
        let mut parts = Vec::new();
        let mut media = Vec::new();
        collect_content(&body, &mut parts, &mut media, false);
        collect_content(&body["quote"], &mut parts, &mut media, true);
        let text: String = parts.join("\n").chars().take(20_000).collect();
        if text.trim().is_empty() && media.is_empty() {
            return None;
        }
        let display = if let Some(chat) = chat {
            format!("企业微信群 {chat}")
        } else {
            format!("企业微信 {sender}")
        };
        Some(Self {
            external: chat.unwrap_or(sender).into(),
            display,
            id,
            request: frame.headers.req_id,
            text,
            media,
        })
    }
}

fn identifier(value: &Value) -> Option<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|value| valid_id(value))
}

fn valid_id(value: &str) -> bool {
    !value.is_empty() && value.len() <= 512 && !value.chars().any(char::is_control)
}

fn collect_content(
    body: &Value,
    parts: &mut Vec<String>,
    media: &mut Vec<media::Media>,
    quoted: bool,
) {
    let text = match body["msgtype"].as_str() {
        Some("text") => body["text"]["content"].as_str().unwrap_or_default(),
        Some("voice") => body["voice"]["content"]
            .as_str()
            .filter(|text| !text.trim().is_empty())
            .unwrap_or("[企业微信未提供语音转写]"),
        Some(kind @ ("image" | "file")) => {
            if media.len() == super::media::MAX_ITEMS {
                "[超过企业微信单条消息的附件数量上限]"
            } else {
                match media::Media::read(&body[kind], kind == "image") {
                    Ok(item) => {
                        media.push(item);
                        match kind {
                            "image" => "[收到企业微信图片]",
                            _ => "[收到企业微信文件]",
                        }
                    }
                    Err(error) => error,
                }
            }
        }
        Some("video") => "[收到视频，暂时无法查看]",
        Some("mixed") => {
            for item in body["mixed"]["msg_item"].as_array().into_iter().flatten() {
                if matches!(item["msgtype"].as_str(), Some("text" | "image")) {
                    collect_content(item, parts, media, quoted);
                }
            }
            ""
        }
        _ => "",
    }
    .trim();
    if !text.is_empty() {
        parts.push(if quoted {
            format!("（引用）{text}")
        } else {
            text.into()
        });
    }
}

struct Outgoing {
    id: String,
    frame: Value,
    ack: oneshot::Sender<i32>,
}

impl Store {
    pub(crate) async fn run_wecom(&self, runtime: Runtime, notify: Notify) {
        self.run_wecom_at(runtime, notify, ENDPOINT, HEARTBEAT, None)
            .await;
    }

    async fn run_wecom_at(
        &self,
        runtime: Runtime,
        notify: Notify,
        endpoint: &str,
        heartbeat: Duration,
        media_fixture: Option<&str>,
    ) {
        let Ok(client) = socket::client().build() else {
            return;
        };
        self.run_channel_workers(move |bot: Bot, stop| {
            let transport = Transport {
                store: self.clone(),
                runtime: runtime.clone(),
                notify: notify.clone(),
                client: client.clone(),
                endpoint: endpoint.into(),
                heartbeat,
                media_fixture: media_fixture.map(str::to_owned),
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
    client: reqwest::Client,
    endpoint: String,
    heartbeat: Duration,
    media_fixture: Option<String>,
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
            let error = match self.connect(bot).await {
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
        let target = Url::parse(&self.endpoint).map_err(|_| "企业微信连接地址无效")?;
        let mut stream = tokio::select! {
            biased;
            _ = self.stop.cancelled() => return Err("企业微信连接已停止".into()),
            result = socket::connect(&self.client,target) => result?,
        };
        let request = request_id(SUBSCRIBE);
        let frame = json!({"cmd":SUBSCRIBE,"headers":{"req_id":request},"body":{"bot_id":bot.id,"secret":bot.secret}});
        if !write(&mut stream, &self.stop, frame).await {
            return Err("无法订阅企业微信机器人".into());
        }
        let subscribed = async {
            while let Some(Ok(msg)) = stream.next().await {
                if let Message::Ping(_) = msg {
                    stream
                        .flush()
                        .await
                        .map_err(|_| "无法确认企业微信连接心跳")?;
                    continue;
                }
                if msg.is_close() {
                    break;
                }
                let Some(frame) = Frame::read(msg) else {
                    continue;
                };
                if frame.cmd == CALLBACK || frame.headers.req_id != request {
                    continue;
                }
                return if frame.errcode == 0 {
                    Ok(())
                } else {
                    Err(format!("企业微信拒绝机器人订阅（{}）", frame.errcode))
                };
            }
            Err("企业微信连接已断开".into())
        };
        tokio::select! {
            biased;
            _ = self.stop.cancelled() => Err("企业微信连接已停止".into()),
            result = time::timeout(ACK_TIMEOUT,subscribed) => {
                result.map_err(|_| "等待企业微信订阅确认超时")??;
                Ok(stream)
            }
        }
    }

    async fn serve(&self, bot: &Bot, stream: &mut socket::Socket) -> String {
        let stop = self.stop.child_token();
        let mut inbox = Inbox::<Inbound>::default();
        let (send, mut outbound) = mpsc::channel::<Outgoing>(16);
        let mut deliveries = FuturesUnordered::new();
        let mut pending = HashMap::<String, oneshot::Sender<i32>>::new();
        let mut heartbeat = time::interval(self.heartbeat);
        heartbeat.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
        let mut pings = Vec::new();
        let error = loop {
            while let Some((room, message)) = inbox.next() {
                let stop = &stop;
                let send = &send;
                deliveries.push(async move {
                    if let Err(error) = self.deliver(bot, stop, send, &message).await
                        && !stop.is_cancelled()
                    {
                        self.store.report_worker(bot, "running", 0, &error);
                    }
                    room
                });
            }
            tokio::select! {
                biased;
                _ = stop.cancelled() => break "企业微信连接已停止",
                Some(room) = deliveries.next(), if !deliveries.is_empty() => inbox.complete(&room),
                _ = heartbeat.tick() => {
                    pending.retain(|_,ack| !ack.is_closed());
                    if pings.len() >= 2 { break "企业微信心跳未确认"; }
                    let id = request_id("ping");
                    let msg = json!({"cmd":"ping","headers":{"req_id":id}});
                    if !write(stream,&stop,msg).await { break "无法发送企业微信心跳"; }
                    pings.push(id);
                }
                incoming = stream.next() => {
                    let message = match incoming {
                        Some(Ok(message)) if !message.is_close() => message,
                        _ => break "企业微信长连接已断开",
                    };
                    if let Message::Ping(_) = message {
                        let flush = tokio::select! {
                            biased;
                            _ = stop.cancelled() => break "企业微信连接已停止",
                            result = time::timeout(WRITE_TIMEOUT,stream.flush()) => result,
                        };
                        if !matches!(flush, Ok(Ok(()))) { break "无法确认企业微信 WebSocket 心跳"; }
                        continue;
                    }
                    let Some(frame) = Frame::read(message) else { continue; };
                    if frame.cmd == CALLBACK {
                        let Some(message) = Inbound::read(frame,bot) else { continue; };
                        let event = digest(&message.id);
                        match stream_inbox::record(&self.store,bot,&event,&message.external,&message.display,inbox.has_room()) {
                            Ok(Admission::Queued) => inbox.push(message.external.clone(),message),
                            Ok(Admission::Ignore) => (),
                            Ok(Admission::Busy) | Err(_) => self.store.report_worker(bot,"running",0,"企业微信消息暂未处理，请稍后重试"),
                        }
                    } else if frame.cmd.is_empty() || frame.cmd == RESPOND {
                        if let Some(ack) = pending.remove(&frame.headers.req_id) {
                            let _ = ack.send(frame.errcode);
                        } else if frame.errcode == 0 && pings.iter().any(|id| id == &frame.headers.req_id) {
                            pings.clear();
                        }
                    } else if frame.cmd == "ping" && frame.errcode == 0 && pings.iter().any(|id| id == &frame.headers.req_id) {
                        pings.clear();
                    }
                }
                Some(outgoing) = outbound.recv() => {
                    // Once an acknowledgement timed out, reuse of the same
                    // request ID would make a late acknowledgement ambiguous.
                    if outgoing.ack.is_closed() { continue; }
                    if pending.contains_key(&outgoing.id) {
                        let _ = outgoing.ack.send(-1);
                        continue;
                    }
                    if !write(stream,&stop,outgoing.frame).await { break "无法发送企业微信回复"; }
                    pending.insert(outgoing.id,outgoing.ack);
                }
            }
        };
        stop.cancel();
        drop(pending);
        drop(outbound);
        while deliveries.next().await.is_some() {}
        error.into()
    }

    async fn deliver(
        &self,
        bot: &Bot,
        stop: &CancellationToken,
        outbound: &mpsc::Sender<Outgoing>,
        message: &Inbound,
    ) -> Result<(), String> {
        let Some(mut route) = stream_inbox::route(&self.store, bot, &message.external)? else {
            return Ok(());
        };
        let provider = route.provider;
        let model = route.model.clone();
        let mut text = message.text.clone();
        let mut last = String::new();
        let input_media = if message.media.is_empty() {
            Default::default()
        } else {
            respond(stop, outbound, message, STREAM_PLACEHOLDER, false).await?;
            last = STREAM_PLACEHOLDER.into();
            let media = media::receive(
                &self.client,
                &message.media,
                self.media_fixture.as_deref(),
                stop,
                &mut text,
            )
            .await;
            if stop.is_cancelled()
                || stream_inbox::route(&self.store, bot, &message.external)?.as_ref()
                    != Some(&route)
            {
                return Ok(());
            }
            media
        };
        let (updates, current) = watch::channel(String::new());
        let agent_item = std::sync::Mutex::new(String::new());
        let publish = self.notify.clone();
        let notify: Notify = std::sync::Arc::new(move |event| {
            let params = &event["params"];
            match event["method"].as_str() {
                Some("item/started") if params["item"]["kind"] == "agentMessage" => {
                    if let Some(id) = params["item"]["id"].as_str() {
                        *agent_item.lock().unwrap() = id.into();
                        updates.send_replace(String::new());
                    }
                }
                Some("item/delta")
                    if params["itemId"].as_str() == Some(agent_item.lock().unwrap().as_str()) =>
                {
                    if let Some(delta) = params["delta"].as_str() {
                        updates.send_modify(|text| {
                            let remaining = STREAM_LIMIT - text.len();
                            text.push_str(&delta[..delta.floor_char_boundary(remaining)]);
                        });
                    }
                }
                _ => {}
            }
            publish(event);
        });
        let reply = {
            let event = digest(&message.id);
            let turn = self.runtime.channel_reply(
                &self.store,
                &mut route,
                &text,
                &event,
                input_media,
                stop,
                notify,
            );
            tokio::pin!(turn);
            let started = time::Instant::now();
            let mut flush = time::interval(STREAM_PACE);
            flush.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    biased;
                    result = &mut turn => break result,
                    _ = flush.tick() => {
                        let mut text = current.borrow().clone();
                        if text.is_empty() && last.is_empty() && started.elapsed() >= STREAM_PLACEHOLDER_DELAY {
                            text = STREAM_PLACEHOLDER.into();
                        }
                        if text.is_empty() || text == last { continue; }
                        if stop.is_cancelled() || !stream_inbox::route(&self.store,bot,&message.external)
                            .ok().flatten().is_some_and(|route| route.provider == provider && route.model == model)
                        {
                            continue;
                        }
                        let result = {
                            let send = respond(stop,outbound,message,&text,false);
                            tokio::pin!(send);
                            // Keep advancing the model while awaiting the acknowledgement.
                            tokio::select! {
                                biased;
                                result = &mut turn => {
                                    send.await?;
                                    break result;
                                }
                                sent = &mut send => sent,
                            }
                        };
                        if let Err(error) = result {
                            // The runtime must retire any turn it has already admitted.
                            let _ = turn.await;
                            return Err(error);
                        }
                        last = text;
                    }
                }
            }
        };
        if stop.is_cancelled()
            || stream_inbox::route(&self.store, bot, &message.external)?.as_ref() != Some(&route)
        {
            return Ok(());
        }
        let text = match reply {
            Ok(Some(text)) => text,
            Ok(None) => "这次没有得到可用的回复，请换个说法再试一次。".into(),
            Err(_) => "处理这条消息时出错了，请稍后再试。".into(),
        };
        respond(stop, outbound, message, &text, true).await
    }
}

fn request_id(prefix: &str) -> String {
    format!("{prefix}-{}", uuid::Uuid::new_v4().simple())
}

async fn respond(
    stop: &CancellationToken,
    outbound: &mpsc::Sender<Outgoing>,
    message: &Inbound,
    text: &str,
    finish: bool,
) -> Result<(), String> {
    let (ack, received) = oneshot::channel();
    let text = &text[..text.floor_char_boundary(STREAM_LIMIT)];
    let frame = json!({"cmd":RESPOND,"headers":{"req_id":message.request},"body":{"msgtype":"stream",
        "stream":{"id":message.id,"content":text,"finish":finish}}});
    let send = async {
        outbound
            .send(Outgoing {
                id: message.request.clone(),
                frame,
                ack,
            })
            .await
            .map_err(|_| "企业微信连接已关闭")?;
        match received.await.map_err(|_| "企业微信回复未获确认")? {
            0 => Ok(()),
            code => Err(format!("企业微信拒绝了回复（{code}）")),
        }
    };
    tokio::select! {
        biased;
        _ = stop.cancelled() => Err("企业微信连接已停止".into()),
        result = time::timeout(ACK_TIMEOUT,send) => result.map_err(|_| "企业微信回复确认超时")?,
    }
}

async fn write(stream: &mut socket::Socket, stop: &CancellationToken, frame: Value) -> bool {
    tokio::select! {
        biased;
        _ = stop.cancelled() => false,
        result = time::timeout(WRITE_TIMEOUT,stream.send(Message::text(frame.to_string()))) => matches!(result,Ok(Ok(()))),
    }
}

#[cfg(test)]
mod tests;
