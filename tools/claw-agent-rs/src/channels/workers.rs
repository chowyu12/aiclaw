use std::{
    collections::{BTreeMap, HashSet},
    future::Future,
    time::Duration,
};

use rusqlite::Connection;
use serde_json::{Value, json};
use tokio::{task::JoinHandle, time};
use tokio_util::sync::CancellationToken;

use super::{BUNDLES, ERROR, Store, accounts, resolve};

pub(super) trait Bot: Clone + PartialEq + Send + 'static {
    const CHANNEL: &'static str;
    const NAME: &'static str;

    fn load(store: &Store, db: &Connection, id: &str) -> Result<Option<Self>, String>;
    fn identity(&self) -> String;
    fn connection(&self) -> &str;
    fn plugin(&self) -> &str;
    fn name(&self) -> &str;

    fn status(&self, state: &str, attempts: u32, error: &str) -> Value {
        json!({"pluginUuid": self.plugin(), "pluginName": Self::NAME,
            "channelId": Self::CHANNEL, "displayName": Self::NAME,
            "connectionId": self.connection(), "connectionName": self.name(),
            "state": state, "attempts": attempts, "lastError": error})
    }
}

pub(super) fn http_client() -> reqwest::ClientBuilder {
    crate::http_client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(Duration::from_secs(8))
}

fn configured<B: Bot>(store: &Store) -> Result<Vec<B>, String> {
    let Some(db) = store.open(false)? else {
        return Ok(Vec::new());
    };
    let tx = db.unchecked_transaction().map_err(|_| ERROR)?;
    let bundle = BUNDLES
        .iter()
        .find(|bundle| bundle.channel() == B::CHANNEL)
        .expect("built-in channel bundle");
    let plugin = resolve(Some(&tx), bundle)?;
    if !plugin.enabled {
        return Ok(Vec::new());
    }
    accounts(&tx, &plugin.uuid)?
        .into_iter()
        .filter_map(|account| B::load(store, &tx, &account.uuid).transpose())
        .collect()
}

struct Worker<B> {
    bot: B,
    stop: CancellationToken,
    task: JoinHandle<()>,
}

impl Store {
    pub(crate) fn stop(&self) {
        self.2.cancel();
    }

    pub(super) fn report_worker<B: Bot>(&self, bot: &B, state: &str, attempts: u32, error: &str) {
        self.1
            .lock()
            .unwrap()
            .insert(bot.connection().into(), bot.status(state, attempts, error));
    }

    pub(super) async fn run_channel_workers<B, F>(&self, start: impl Fn(B, CancellationToken) -> F)
    where
        B: Bot,
        F: Future<Output = ()> + Send + 'static,
    {
        let mut workers: BTreeMap<String, Worker<B>> = BTreeMap::new();
        let mut ticker = time::interval(Duration::from_millis(800));
        loop {
            tokio::select! {
                biased;
                _ = self.2.cancelled() => break,
                _ = ticker.tick() => {}
            }
            let store = self.clone();
            // A failed configuration read retires the workers until the store recovers.
            let bots = tokio::task::spawn_blocking(move || configured::<B>(&store))
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default();
            let mut current = BTreeMap::new();
            let mut duplicates = BTreeMap::new();
            let mut used = HashSet::new();
            for bot in bots {
                let id = bot.connection().to_owned();
                if used.insert(bot.identity()) {
                    current.insert(id, bot);
                } else {
                    let error = format!("同一个 {} 机器人已用于另一个连接", B::NAME);
                    duplicates.insert(id, bot.status("failed", 0, &error));
                }
            }
            self.1
                .lock()
                .unwrap()
                .retain(|id, status| status["channelId"] != B::CHANNEL || current.contains_key(id));
            let stale: Vec<_> = workers
                .iter()
                .filter(|(id, worker)| {
                    worker.task.is_finished() || current.get(*id) != Some(&worker.bot)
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
                workers.entry(id).or_insert_with(|| {
                    let stop = self.2.child_token();
                    let task = tokio::spawn(start(bot.clone(), stop.clone()));
                    Worker { bot, stop, task }
                });
            }
        }
        for worker in workers.into_values() {
            worker.stop.cancel();
            let _ = worker.task.await;
        }
        self.1
            .lock()
            .unwrap()
            .retain(|_, status| status["channelId"] != B::CHANNEL);
    }
}
