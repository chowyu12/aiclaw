use std::{
    collections::{HashSet, VecDeque},
    time::Duration,
};

use base64::prelude::*;
use futures_util::{StreamExt, stream::FuturesUnordered};
use reqwest::Client;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::time;
use tokio_util::sync::CancellationToken;

use super::{ERROR, RELAY, Store, Values, lookup, media, relay_url, settings};
use crate::{
    channels::{
        Route, account, bindings,
        workers::{self, Bot as _},
    },
    runtime::{Notify, Runtime},
};

const VERSION: &str = "1.0.3";
const READ_LIMIT: usize = 1024 * 1024;
const HASH_HISTORY: i64 = 4096;
const CONCURRENT_CONVERSATIONS: usize = 4;
// Pause new polls under load. A response already in progress may add one
// batch above this threshold, bounded by READ_LIMIT.
const POLL_BACKLOG: usize = 32;

#[derive(Clone, PartialEq)]
struct Bot {
    plugin: String,
    connection: String,
    name: String,
    token: String,
    id: String,
    relay: String,
}

impl workers::Bot for Bot {
    const CHANNEL: &'static str = "wechat";
    const NAME: &'static str = "微信";

    fn load(store: &Store, db: &Connection, id: &str) -> Result<Option<Self>, String> {
        let Some(account) = account(db, id)? else {
            return Ok(None);
        };
        let Some(plugin) = lookup(db, &account.owner)? else {
            return Ok(None);
        };
        if !plugin.enabled || plugin.bundle.channel() != Self::CHANNEL {
            return Ok(None);
        }
        let fields = settings::definitions(&plugin.bundle.manifest)?;
        let config = Values::read_scope(db, &plugin.uuid, id, &fields).map_err(|_| ERROR)?;
        let Some(token) = config
            .value(&store.0, "bot_token")
            .filter(|value| !value.is_empty())
        else {
            return Ok(None);
        };
        let Some(bot_id) = config
            .value(&store.0, "ilink_bot_id")
            .filter(|value| !value.is_empty())
        else {
            return Ok(None);
        };
        let relay = config
            .value(&store.0, "base_url")
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| RELAY.into());
        Ok(Some(Self {
            plugin: plugin.uuid,
            connection: account.uuid,
            name: account.name,
            token,
            id: bot_id,
            relay,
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
    fn key(&self) -> String {
        let key = format!("{}\0{}", self.relay.trim_end_matches('/'), self.id);
        hash(&key)
    }

    fn current(&self, store: &Store, db: &Connection) -> Result<bool, String> {
        Ok(Self::load(store, db, &self.connection)?.is_some_and(|bot| {
            bot.plugin == self.plugin && bot.token == self.token && bot.key() == self.key()
        }))
    }

    fn cursor(&self, db: &Connection, key: &str) -> Result<String, String> {
        db.query_row(
            "SELECT cursor FROM rust_wechat_cursors WHERE connection_id=?1 AND bot_key=?2",
            params![self.connection, key],
            |row| row.get(0),
        )
        .optional()
        .map(|cursor| cursor.unwrap_or_default())
        .map_err(|_| ERROR.into())
    }

    fn accept_batch(
        &self,
        store: &Store,
        before: &str,
        after: &str,
        messages: Vec<Message>,
    ) -> Result<Option<Vec<Message>>, String> {
        if before == after && messages.is_empty() {
            return Ok(Some(Vec::new()));
        }
        let key = self.key();
        store.write(|db| {
            if !self.current(store, db)? || self.cursor(db, &key)? != before {
                return Ok(None);
            }
            let mut allowed = Vec::new();
            let received = !messages.is_empty();
            for message in messages {
                let fresh = db.execute(
                    "INSERT OR IGNORE INTO rust_wechat_receipts(connection_id,bot_key,event_key) VALUES (?1,?2,?3)",
                    params![self.connection, key, message.event],
                ).map_err(|_| ERROR)?;
                if fresh == 1 && bindings::observe_binding(db, &self.plugin, Self::CHANNEL,
                    &self.connection, &message.sender, &format!("微信 {}",message.sender))?.is_some() {
                    allowed.push(message);
                }
            }
            if received {
                db.execute(
                    "DELETE FROM rust_wechat_receipts WHERE connection_id=?1 AND id <= (
                        SELECT id FROM rust_wechat_receipts WHERE connection_id=?1 ORDER BY id DESC LIMIT 1 OFFSET ?2)",
                    params![self.connection, HASH_HISTORY],
                ).map_err(|_| ERROR)?;
            }
            db.execute(
                "INSERT INTO rust_wechat_cursors(connection_id,bot_key,cursor) VALUES (?1,?2,?3)
                 ON CONFLICT(connection_id) DO UPDATE SET bot_key=excluded.bot_key,cursor=excluded.cursor",
                params![self.connection,key,after],
            ).map_err(|_| ERROR)?;
            Ok(Some(allowed))
        })
    }

    fn route(&self, store: &Store, sender: &str) -> Result<Option<Route>, String> {
        let Some(db) = store.open(false)? else {
            return Ok(None);
        };
        let tx = db.unchecked_transaction().map_err(|_| ERROR)?;
        if !self.current(store, &tx)? {
            return Ok(None);
        }
        bindings::read_route(&tx, &self.plugin, Self::CHANNEL, &self.connection, sender)
    }
}

impl Store {
    pub(crate) async fn run_wechat(&self, runtime: Runtime, notify: Notify) {
        self.run_wechat_at(runtime, notify, None).await;
    }

    async fn run_wechat_at(&self, runtime: Runtime, notify: Notify, endpoint: Option<&str>) {
        let Ok(client) = workers::http_client().build() else {
            return;
        };
        self.run_channel_workers(move |bot: Bot, stop| {
            let client = client.clone();
            let store = self.clone();
            let runtime = runtime.clone();
            let notify = notify.clone();
            let endpoint = endpoint.map(str::to_owned);
            async move {
                store.report_worker(&bot, "starting", 0, "");
                let cdn = endpoint.clone().unwrap_or_else(|| media::CDN.into());
                let relay = match endpoint {
                    Some(endpoint) => endpoint,
                    None => match relay_url(&bot.relay) {
                        Ok(url) => url.to_string(),
                        Err(error) => {
                            store.report_worker(&bot, "failed", 0, &error);
                            // Wait for changed configuration instead of continually restarting.
                            stop.cancelled().await;
                            return;
                        }
                    },
                };
                let random = uuid::Uuid::new_v4();
                let bytes = random.as_bytes()[..4].try_into().expect("four UIN bytes");
                let uin = BASE64_STANDARD.encode(u32::from_be_bytes(bytes).to_string());
                Poller {
                    client,
                    store,
                    runtime,
                    notify,
                    stop,
                    relay,
                    cdn,
                    uin,
                }
                .run(&bot)
                .await;
            }
        })
        .await;
    }
}

struct Poller {
    client: Client,
    store: Store,
    runtime: Runtime,
    notify: Notify,
    stop: CancellationToken,
    relay: String,
    cdn: String,
    uin: String,
}

#[derive(Deserialize)]
struct Updates {
    #[serde(flatten)]
    status: RelayStatus,
    #[serde(default)]
    get_updates_buf: String,
    #[serde(default)]
    msgs: Vec<Value>,
}

#[derive(Deserialize)]
struct RelayStatus {
    #[serde(default)]
    ret: i32,
    #[serde(default)]
    errcode: i32,
}

impl RelayStatus {
    fn check(&self) -> Result<(), String> {
        if self.ret == 0 && self.errcode == 0 {
            return Ok(());
        }
        Err(format!(
            "微信中继拒绝请求（{} / {}），请检查连接或重新扫码",
            self.ret, self.errcode
        ))
    }
}

#[derive(Deserialize)]
struct TypingConfig {
    #[serde(flatten)]
    status: RelayStatus,
    #[serde(default)]
    typing_ticket: String,
}

struct Message {
    sender: String,
    context: String,
    text: String,
    media: Vec<media::MediaItem>,
    event: String,
}

impl Message {
    fn read(raw: Value, cursor: &str, index: usize) -> Option<Self> {
        if raw["message_type"].as_u64()? != 1 {
            return None;
        }
        let sender = raw["from_user_id"].as_str()?.trim();
        let context = raw["context_token"].as_str()?;
        if sender.is_empty()
            || sender.len() > 512
            || sender.chars().any(char::is_control)
            || context.is_empty()
            || context.len() > 8192
        {
            return None;
        }
        let mut parts = Vec::new();
        let mut media = Vec::new();
        for item in raw["item_list"].as_array()? {
            collect_content(&mut parts, &mut media, item, 0);
        }
        let text: String = parts.join("\n").chars().take(20_000).collect();
        if text.trim().is_empty() && media.is_empty() {
            return None;
        }
        let stable_id = ["message_id", "client_id", "seq"]
            .into_iter()
            .find_map(|key| {
                let value = &raw[key];
                value
                    .as_str()
                    .filter(|text| !text.is_empty() && *text != "0")
                    .map(str::to_owned)
                    .or_else(|| {
                        value
                            .as_u64()
                            .filter(|id| *id != 0)
                            .map(|id| id.to_string())
                    })
                    .map(|id| format!("{key}:{id}"))
            });
        // Some relays omit message IDs. Include the returned cursor and position so
        // repeated polling of that batch does not cause a second reply.
        let identity = stable_id.unwrap_or_else(|| format!("batch:{cursor}:{index}:{raw}"));
        let event = hash(&format!("{sender}\0{identity}"));
        Some(Self {
            sender: sender.into(),
            context: context.into(),
            text,
            media,
            event,
        })
    }
}

fn hash(input: &str) -> String {
    BASE64_URL_SAFE_NO_PAD.encode(Sha256::digest(input.as_bytes()))
}

fn collect_content(
    parts: &mut Vec<String>,
    files: &mut Vec<media::MediaItem>,
    item: &Value,
    depth: usize,
) {
    let text = match item["type"].as_u64() {
        Some(1) => item["text_item"]["text"].as_str().unwrap_or_default(),
        Some(kind @ (2 | 4)) => {
            if files.len() >= media::MAX_ITEMS {
                "[超出单条消息的微信附件数量上限]"
            } else if let Some(file) = media::MediaItem::parse(item, kind) {
                files.push(file);
                ""
            } else {
                "[微信附件信息不完整]"
            }
        }
        Some(3) => item["voice_item"]["text"]
            .as_str()
            .filter(|text| !text.trim().is_empty())
            .unwrap_or("[收到语音，微信未提供转写]"),
        Some(5) => "[收到视频，此连接暂时只能处理文本]",
        _ => "",
    }
    .trim();
    if !text.is_empty() {
        parts.push(if depth == 0 {
            text.into()
        } else {
            format!("（引用）{text}")
        });
    }
    if depth < 8
        && let Some(reference) = item["ref_msg"].get("message_item")
    {
        collect_content(parts, files, reference, depth + 1);
    }
}

impl Poller {
    async fn run(&self, bot: &Bot) {
        let mut pending = VecDeque::<Message>::new();
        let mut active = HashSet::new();
        let mut deliveries = FuturesUnordered::new();
        let mut failures = 0u32;
        let mut poll = Box::pin(self.poll_after(bot, Duration::ZERO));
        while !self.stop.is_cancelled() {
            while active.len() < CONCURRENT_CONVERSATIONS {
                let Some(index) = pending
                    .iter()
                    .position(|message| !active.contains(&message.sender))
                else {
                    break;
                };
                let message = pending.remove(index).expect("queued message");
                active.insert(message.sender.clone());
                deliveries.push(async move {
                    if let Err(error) = self.deliver(bot, &message).await
                        && !self.stop.is_cancelled()
                    {
                        self.store.report_worker(bot, "running", 0, &error);
                    }
                    message.sender
                });
            }
            tokio::select! {
                biased;
                _ = self.stop.cancelled() => break,
                Some(sender) = deliveries.next(), if !deliveries.is_empty() => {
                    active.remove(&sender);
                }
                result = &mut poll, if pending.len() < POLL_BACKLOG => {
                    let delay = match result {
                        Ok(None) => break,
                        Ok(Some(messages)) => {
                            pending.extend(messages);
                            failures = 0;
                            Duration::from_millis(100)
                        }
                        Err(_) if self.stop.is_cancelled() => break,
                        Err(error) => {
                            failures = failures.saturating_add(1);
                            self.store.report_worker(bot, "retrying", failures, &error);
                            Duration::from_secs((3_u64 << failures.saturating_sub(1).min(4)).min(60))
                        }
                    };
                    poll.set(self.poll_after(bot, delay));
                }
            }
        }
        // Let admitted turns observe cancellation and retire their runtime state.
        self.stop.cancel();
        while deliveries.next().await.is_some() {}
    }

    async fn poll_after(&self, bot: &Bot, delay: Duration) -> Result<Option<Vec<Message>>, String> {
        time::sleep(delay).await;
        self.poll(bot).await
    }

    async fn poll(&self, bot: &Bot) -> Result<Option<Vec<Message>>, String> {
        let Some(db) = self.store.open(false)? else {
            return Ok(None);
        };
        let cursor = bot.cursor(&db, &bot.key())?;
        drop(db);
        let updates: Updates = self
            .call(bot, "getupdates", json!({"get_updates_buf":cursor}), 70)
            .await?;
        updates.status.check()?;
        let next = if updates.get_updates_buf.is_empty() {
            &cursor
        } else {
            &updates.get_updates_buf
        };
        if next.len() > 64 * 1024 {
            return Err("微信消息游标过长".into());
        }
        let messages: Vec<_> = updates
            .msgs
            .into_iter()
            .enumerate()
            .filter_map(|(index, value)| Message::read(value, next, index))
            .collect();
        let allowed = bot.accept_batch(&self.store, &cursor, next, messages)?;
        if allowed.is_some() {
            self.store.report_worker(bot, "running", 0, "");
        }
        Ok(allowed)
    }

    async fn deliver(&self, bot: &Bot, message: &Message) -> Result<(), String> {
        let Some(mut route) = bot.route(&self.store, &message.sender)? else {
            return Ok(());
        };
        let mut text = message.text.clone();
        let media = media::receive(
            &self.client,
            &self.cdn,
            &message.media,
            &self.stop,
            &mut text,
        )
        .await;
        // Authorization may have changed during the media download.
        if self.stop.is_cancelled()
            || bot.route(&self.store, &message.sender)?.as_ref() != Some(&route)
        {
            return Ok(());
        }
        let reply = {
            let turn = self.runtime.channel_reply(
                &self.store,
                &mut route,
                &text,
                &message.event,
                media,
                &self.stop,
                self.notify.clone(),
            );
            tokio::pin!(turn);
            tokio::select! {
                biased;
                result = &mut turn => result,
                _ = self.send_typing(bot, message) => turn.await,
            }?
        };
        let Some(reply) = reply else {
            return Ok(());
        };
        let chars: Vec<_> = reply.chars().take(16_000).collect();
        for (index, chunk) in chars.chunks(2000).enumerate() {
            if bot.route(&self.store, &message.sender)?.as_ref() != Some(&route) {
                break;
            }
            let text: String = chunk.iter().collect();
            let receipt = hash(&format!("{}:{}:{index}", bot.id, message.event));
            let client_id = format!("aiclaw-{}", &receipt[..32]);
            let status: RelayStatus = self.call(bot, "sendmessage", json!({"msg":{
                "from_user_id":bot.id,"to_user_id":message.sender,"context_token":message.context,
                "client_id":client_id,"message_type":2,"message_state":2,
                "item_list":[{"type":1,"text_item":{"text":text}}]
            }}), 15).await?;
            status.check()?;
        }
        Ok(())
    }

    async fn send_typing(&self, bot: &Bot, message: &Message) -> Result<(), String> {
        let config: TypingConfig = self
            .call(
                bot,
                "getconfig",
                json!({
                    "ilink_user_id":message.sender,"context_token":message.context
                }),
                10,
            )
            .await?;
        config.status.check()?;
        if config.typing_ticket.is_empty() || bot.route(&self.store, &message.sender)?.is_none() {
            return Ok(());
        }
        let status: RelayStatus = self
            .call(
                bot,
                "sendtyping",
                json!({
                    "ilink_user_id":message.sender,"typing_ticket":config.typing_ticket,"status":1
                }),
                10,
            )
            .await?;
        status.check()
    }

    async fn call<T: DeserializeOwned>(
        &self,
        bot: &Bot,
        method: &str,
        mut payload: Value,
        seconds: u64,
    ) -> Result<T, String> {
        payload["base_info"] = json!({"channel_version":VERSION});
        let request = async {
            let mut response = self
                .client
                .post(format!(
                    "{}/ilink/bot/{method}",
                    self.relay.trim_end_matches('/')
                ))
                .header("AuthorizationType", "ilink_bot_token")
                .bearer_auth(&bot.token)
                .header("X-WECHAT-UIN", &self.uin)
                .timeout(Duration::from_secs(seconds))
                .json(&payload)
                .send()
                .await
                .map_err(|_| "连接微信中继失败")?;
            if !response.status().is_success() {
                return Err(format!("微信中继返回 HTTP {}", response.status().as_u16()));
            }
            let mut data = Vec::new();
            while let Some(chunk) = response.chunk().await.map_err(|_| "读取微信中继响应失败")?
            {
                if data.len() + chunk.len() > READ_LIMIT {
                    return Err("微信中继响应超过大小限制".into());
                }
                data.extend_from_slice(&chunk);
            }
            serde_json::from_slice(&data).map_err(|_| "微信中继响应格式无效".into())
        };
        tokio::select! {
            biased;
            _ = self.stop.cancelled() => Err("微信连接已停止".into()),
            result = request => result,
        }
    }
}

#[cfg(test)]
mod tests;
