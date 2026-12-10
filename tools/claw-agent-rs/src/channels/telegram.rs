use std::{collections::BTreeMap, time::Duration};

use reqwest::Client;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::{task::JoinHandle, time};
use tokio_util::sync::CancellationToken;

use super::{BUNDLES, ERROR, Store, account, accounts, lookup, resolve};
use crate::{
    desktop_plugins::settings::{self, Values},
    runtime::Runtime,
};

const API: &str = "https://api.telegram.org";
const RESPONSE_LIMIT: usize = 1024 * 1024;

#[derive(Clone)]
pub(super) struct Bot {
    pub(super) plugin: String,
    pub(super) connection: String,
    pub(super) token: String,
    name: String,
}

impl Bot {
    pub(super) fn key(&self) -> String {
        let hash = Sha256::digest(self.token.as_bytes());
        hash.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    fn status(&self, state: &str, attempts: u32, error: &str) -> Value {
        json!({"pluginUuid":self.plugin,"pluginName":"Telegram","channelId":"telegram",
            "displayName":"Telegram","connectionId":self.connection,"connectionName":self.name,
            "state":state,"attempts":attempts,"lastError":error})
    }
}

pub(super) fn bot(store: &Store, db: &Connection, connection: &str) -> Result<Option<Bot>, String> {
    let Some(account) = account(db, connection)? else {
        return Ok(None);
    };
    let Some(plugin) = lookup(db, &account.owner)? else {
        return Ok(None);
    };
    if plugin.bundle.channel() != "telegram" || !plugin.enabled {
        return Ok(None);
    }
    let fields = settings::definitions(&plugin.bundle.manifest)?;
    let config = Values::read_scope(db, &plugin.uuid, connection, &fields).map_err(|_| ERROR)?;
    let Some(token) = config.value(&store.0, "bot_token") else {
        return Ok(None);
    };
    Ok(Some(Bot {
        plugin: plugin.uuid,
        connection: account.uuid,
        name: account.name,
        token,
    }))
}

fn configured(store: &Store) -> Result<Vec<Bot>, String> {
    let Some(db) = store.open(false)? else {
        return Ok(Vec::new());
    };
    let tx = db.unchecked_transaction().map_err(|_| ERROR)?;
    let bundle = BUNDLES
        .iter()
        .find(|bundle| bundle.channel() == "telegram")
        .expect("Telegram bundle");
    let plugin = resolve(Some(&tx), bundle)?;
    if !plugin.enabled {
        return Ok(Vec::new());
    }
    accounts(&tx, &plugin.uuid)?
        .into_iter()
        .filter_map(|account| bot(store, &tx, &account.uuid).transpose())
        .collect()
}

struct Worker {
    token: String,
    name: String,
    stop: CancellationToken,
    task: JoinHandle<()>,
}

impl Store {
    pub(crate) async fn run_telegram(&self, runtime: Runtime, notify: crate::runtime::Notify) {
        self.run_telegram_at(runtime, notify, API).await;
    }

    pub(crate) fn stop(&self) {
        self.2.cancel();
    }

    async fn run_telegram_at(
        &self,
        runtime: Runtime,
        notify: crate::runtime::Notify,
        endpoint: &str,
    ) {
        let Ok(client) = crate::http_client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .connect_timeout(Duration::from_secs(8))
            .timeout(Duration::from_secs(37))
            .build()
        else {
            return;
        };
        let mut workers: BTreeMap<String, Worker> = BTreeMap::new();
        let mut ticker = time::interval(Duration::from_millis(800));
        loop {
            tokio::select! {
                biased;
                _ = self.2.cancelled() => break,
                _ = ticker.tick() => {}
            }
            let store = self.clone();
            // If the settings store is unreadable, retire live workers until it recovers.
            let bots = tokio::task::spawn_blocking(move || configured(&store))
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default();
            let mut current = BTreeMap::new();
            let mut duplicates = BTreeMap::new();
            let mut used = std::collections::HashSet::new();
            for bot in bots {
                if used.insert(bot.key()) {
                    current.insert(bot.connection.clone(), bot);
                } else {
                    duplicates.insert(
                        bot.connection.clone(),
                        bot.status("failed", 0, "同一个 Telegram 机器人已用于另一个连接"),
                    );
                }
            }
            self.1
                .lock()
                .unwrap()
                .retain(|id, _| current.contains_key(id));
            let stale: Vec<_> = workers
                .iter()
                .filter(|(id, worker)| {
                    worker.task.is_finished()
                        || current
                            .get(*id)
                            .is_none_or(|bot| bot.token != worker.token || bot.name != worker.name)
                })
                .map(|(id, _)| id.clone())
                .collect();
            for id in stale {
                let worker = workers.remove(&id).expect("existing worker");
                worker.stop.cancel();
                let _ = worker.task.await;
                self.1.lock().unwrap().remove(&id);
            }
            self.1.lock().unwrap().extend(duplicates);
            for (id, bot) in current {
                if workers.contains_key(&id) {
                    continue;
                }
                let stop = self.2.child_token();
                let token = bot.token.clone();
                let name = bot.name.clone();
                let context = Poller {
                    client: client.clone(),
                    endpoint: endpoint.into(),
                    store: self.clone(),
                    runtime: runtime.clone(),
                    notify: notify.clone(),
                    stop: stop.clone(),
                };
                let task = tokio::spawn(async move {
                    context.run(bot).await;
                });
                workers.insert(
                    id,
                    Worker {
                        token,
                        name,
                        stop,
                        task,
                    },
                );
            }
        }
        for worker in workers.into_values() {
            worker.stop.cancel();
            let _ = worker.task.await;
        }
        self.1.lock().unwrap().clear();
    }
}

struct Poller {
    client: Client,
    endpoint: String,
    store: Store,
    runtime: Runtime,
    notify: crate::runtime::Notify,
    stop: CancellationToken,
}

impl Poller {
    async fn run(&self, bot: Bot) {
        let Ok(offset) = self.offset(&bot) else {
            return;
        };
        let mut next = offset;
        let mut failures = 0u32;
        while !self.stop.is_cancelled() {
            self.report(
                &bot,
                if failures == 0 {
                    "starting"
                } else {
                    "retrying"
                },
                failures,
                "",
            );
            match self.poll(&bot, &mut next).await {
                Ok(()) => break,
                Err(error) => {
                    if self.stop.is_cancelled() {
                        break;
                    }
                    failures = failures.saturating_add(1);
                    self.report(&bot, "retrying", failures, error);
                    let delay =
                        Duration::from_secs((3_u64 << failures.saturating_sub(1).min(4)).min(60));
                    tokio::select! { _ = self.stop.cancelled()=>break, _ = time::sleep(delay)=>{} }
                }
            }
        }
    }

    fn offset(&self, bot: &Bot) -> Result<i64, String> {
        let Some(db) = self.store.open(false)? else {
            return Ok(0);
        };
        db.query_row(
            "SELECT next_offset FROM rust_telegram_offsets WHERE connection_id=?1 AND bot_key=?2",
            params![bot.connection, bot.key()],
            |row| row.get(0),
        )
        .optional()
        .map(|offset| offset.unwrap_or(0))
        .map_err(|_| ERROR.into())
    }

    fn report(&self, bot: &Bot, state: &str, attempts: u32, error: &str) {
        self.store
            .1
            .lock()
            .unwrap()
            .insert(bot.connection.clone(), bot.status(state, attempts, error));
    }

    async fn poll(&self, bot: &Bot, next: &mut i64) -> Result<(), &'static str> {
        if !valid_token(&bot.token) {
            return Err("Telegram 机器人令牌格式无效");
        }
        let account: User = self.call(bot, "getMe", json!({})).await?;
        if account.id <= 0 || account.username.is_empty() {
            return Err("Telegram 机器人身份验证失败");
        }
        while !self.stop.is_cancelled() {
            let mut updates: Vec<Update> = self
                .call(
                    bot,
                    "getUpdates",
                    json!({
                        "offset":*next,"limit":20,"timeout":25,"allowed_updates":["message"]
                    }),
                )
                .await?;
            self.report(bot, "running", 0, "");
            updates.sort_unstable_by_key(|update| update.update_id);
            for update in updates {
                if update.update_id < *next || self.stop.is_cancelled() {
                    continue;
                }
                let next_id = update
                    .update_id
                    .checked_add(1)
                    .ok_or("Telegram 更新标识无效")?;
                if let Some(message) = update
                    .message
                    .and_then(|message| normalize(message, &account))
                {
                    let route = self
                        .store
                        .observe_telegram(bot, &message.external, &message.display, next_id)
                        .map_err(|_| "无法登记 Telegram 会话")?;
                    if let Some(mut route) = route {
                        let result = self
                            .runtime
                            .channel_reply(
                                &self.store,
                                &mut route,
                                &message.text,
                                update.update_id,
                                &self.stop,
                                self.notify.clone(),
                            )
                            .await;
                        match result {
                            Ok(Some(text)) => {
                                if let Err(error) = self.reply(bot, &route, &message, &text).await {
                                    self.report(bot, "running", 0, error);
                                }
                            }
                            Ok(None) => {}
                            Err(error) => self.report(bot, "running", 0, error),
                        }
                    }
                }
                *next = next_id;
            }
            tokio::select! { _ = self.stop.cancelled()=>break, _ = time::sleep(Duration::from_millis(100))=>{} }
        }
        Ok(())
    }

    async fn reply(
        &self,
        bot: &Bot,
        route: &super::Route,
        message: &Inbound,
        text: &str,
    ) -> Result<(), &'static str> {
        let chars: Vec<char> = text.chars().take(16_000).collect();
        for chunk in chars.chunks(2000) {
            if !self
                .store
                .telegram_route_active(bot, route)
                .map_err(|_| "无法核对 Telegram 放行记录")?
            {
                return Ok(());
            }
            let text: String = chunk.iter().collect();
            let mut payload = json!({"chat_id":message.chat,"text":text});
            if let Some(topic) = message.topic {
                payload["message_thread_id"] = json!(topic);
            }
            self.call::<Value>(bot, "sendMessage", payload).await?;
        }
        Ok(())
    }

    async fn call<T: DeserializeOwned>(
        &self,
        bot: &Bot,
        method: &str,
        payload: Value,
    ) -> Result<T, &'static str> {
        let query = async {
            let mut response = self
                .client
                .post(format!("{}/bot{}/{}", self.endpoint, bot.token, method))
                .json(&payload)
                .send()
                .await
                .map_err(|_| "连接 Telegram 失败")?;
            if !response.status().is_success() {
                return Err("Telegram 拒绝了请求，请检查机器人凭据和连接");
            }
            let mut data = Vec::new();
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(|_| "读取 Telegram 响应失败")?
            {
                if data.len() + chunk.len() > RESPONSE_LIMIT {
                    return Err("Telegram 响应超过大小限制");
                }
                data.extend_from_slice(&chunk);
            }
            let envelope: Envelope<T> =
                serde_json::from_slice(&data).map_err(|_| "Telegram 响应格式无效")?;
            if !envelope.ok {
                return Err("Telegram 拒绝了请求");
            }
            envelope.result.ok_or("Telegram 响应缺少结果")
        };
        tokio::select! {
            biased;
            _ = self.stop.cancelled()=>Err("Telegram 连接已停止"),
            result = query=>result,
        }
    }
}

#[derive(Deserialize)]
struct Envelope<T> {
    ok: bool,
    result: Option<T>,
}

#[derive(Deserialize)]
struct User {
    id: i64,
    #[serde(default)]
    is_bot: bool,
    #[serde(default)]
    username: String,
}

#[derive(Deserialize)]
struct Update {
    update_id: i64,
    message: Option<Message>,
}

#[derive(Deserialize)]
struct Message {
    message_id: i64,
    message_thread_id: Option<i64>,
    text: Option<String>,
    from: Option<User>,
    chat: Chat,
    reply_to_message: Option<Reply>,
    #[serde(default)]
    entities: Vec<Entity>,
}

#[derive(Deserialize)]
struct Reply {
    from: Option<User>,
}
#[derive(Deserialize)]
struct Chat {
    id: i64,
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    title: String,
}
#[derive(Deserialize)]
struct Entity {
    #[serde(rename = "type")]
    kind: String,
    offset: usize,
    length: usize,
}

struct Inbound {
    chat: i64,
    topic: Option<i64>,
    external: String,
    display: String,
    text: String,
}

fn valid_token(token: &str) -> bool {
    token.len() <= 256
        && token.split_once(':').is_some_and(|(id, secret)| {
            !id.is_empty()
                && id.bytes().all(|byte| byte.is_ascii_digit())
                && !secret.is_empty()
                && secret
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        })
}

fn normalize(message: Message, bot: &User) -> Option<Inbound> {
    let sender = message.from?;
    if sender.is_bot || message.chat.id == 0 || message.message_id <= 0 {
        return None;
    }
    let mut text = message.text?;
    match message.chat.kind.as_str() {
        "private" => (),
        "group" | "supergroup" => {
            let replied = message
                .reply_to_message
                .and_then(|reply| reply.from)
                .is_some_and(|user| user.id == bot.id);
            let target = format!("@{}", bot.username);
            let utf: Vec<u16> = text.encode_utf16().collect();
            let mention = message
                .entities
                .into_iter()
                .filter(|e| e.kind == "mention")
                .find_map(|e| {
                    let end = e.offset.checked_add(e.length)?;
                    let value = String::from_utf16(utf.get(e.offset..end)?).ok()?;
                    value
                        .eq_ignore_ascii_case(&target)
                        .then_some((e.offset, end))
                });
            match mention {
                Some((start, end)) => {
                    text = String::from_utf16_lossy(&[&utf[..start], &utf[end..]].concat())
                }
                None if !replied => return None,
                _ => (),
            }
        }
        _ => return None,
    }
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let chat = message.chat.id;
    let topic = message.message_thread_id.filter(|id| *id > 0);
    let external = topic.map_or_else(|| chat.to_string(), |topic| format!("{chat}/{topic}"));
    let display = if message.chat.title.is_empty() {
        sender.username
    } else {
        message.chat.title
    };
    Some(Inbound {
        chat,
        topic,
        external,
        display: display.chars().take(200).collect(),
        text: text.into(),
    })
}

#[cfg(test)]
mod tests;
