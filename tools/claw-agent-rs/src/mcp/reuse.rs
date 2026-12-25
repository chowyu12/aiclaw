use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use super::{CONNECT_TIMEOUT, Catalog, Client, Connection, Mounted, Redactor, Server, Tool, oauth};

const MAX_CACHED_CONNECTIONS: usize = 64;
const IDLE_LIMIT: Duration = Duration::from_secs(15 * 60);
pub(super) type Fingerprint = [u8; 32];

#[derive(Default)]
pub(super) struct Pool {
    entries: HashMap<(String, String), Entry>,
    directories: HashMap<Fingerprint, super::lazy::Directory>,
}

struct Entry {
    fingerprint: Fingerprint,
    used_at: Instant,
    slot: Arc<Slot>,
    mobile_connection: Option<String>,
}

pub(super) struct Slot {
    retired: CancellationToken,
    pub(super) directory: super::lazy::Directory,
    opening: tokio::sync::Mutex<()>,
    connection: Mutex<Option<Arc<Connection>>>,
}

impl Slot {
    fn new(directory: super::lazy::Directory) -> Self {
        Self {
            retired: CancellationToken::new(),
            directory,
            opening: Default::default(),
            connection: Mutex::new(None),
        }
    }

    pub(super) fn live(&self) -> Option<Arc<Connection>> {
        self.connection
            .lock()
            .unwrap()
            .as_ref()
            .filter(|c| !c.is_closed())
            .cloned()
    }

    pub(super) fn is_retired(&self) -> bool {
        self.retired.is_cancelled()
    }

    fn retire(&self) {
        self.retired.cancel();
        self.connection.lock().unwrap().take();
    }

    pub(super) async fn acquire(
        &self,
        server: &Server,
        oauth: &oauth::Manager,
    ) -> Result<Arc<Connection>, String> {
        tokio::select! {
            biased;
            _ = self.retired.cancelled() => Err("MCP 服务配置已更新".into()),
            result = self.open(server, oauth) => result,
        }
    }

    async fn open(
        &self,
        server: &Server,
        oauth: &oauth::Manager,
    ) -> Result<Arc<Connection>, String> {
        let _guard = self.opening.lock().await;
        {
            let mut connection = self.connection.lock().unwrap();
            if let Some(existing) = connection.as_ref().filter(|client| !client.is_closed()) {
                return Ok(existing.clone());
            }
            connection.take();
        }
        let connection = Arc::new(server.open(oauth).await?);
        let mut cached = self.connection.lock().unwrap();
        if self.is_retired() {
            return Err("MCP 服务配置已更新".into());
        }
        *cached = Some(connection.clone());
        Ok(connection)
    }
}

impl Pool {
    pub(super) fn retire_mobile(&mut self, id: &str) {
        self.directories
            .retain(|_, d| d.mobile.as_deref() != Some(id));
        self.entries.retain(|_, entry| {
            if entry.mobile_connection.as_deref() == Some(id) {
                entry.slot.retire();
                false
            } else {
                true
            }
        });
    }

    pub(super) fn reconcile<'a>(
        &mut self,
        configured: impl Iterator<Item = (&'a str, Fingerprint)>,
    ) {
        self.reconcile_for(None, configured);
    }

    pub(super) fn reconcile_for<'a>(
        &mut self,
        session: Option<&str>,
        configured: impl Iterator<Item = (&'a str, Fingerprint)>,
    ) {
        let current = configured.collect::<HashMap<_, _>>();
        self.directories.retain(|key, d| {
            d.fresh() && (session.is_some() || current.values().any(|v| v == key))
        });
        self.entries.retain(|(owner, id), entry| {
            if session.is_some_and(|session| session != owner)
                || current.get(id.as_str()) == Some(&entry.fingerprint)
            {
                true
            } else {
                entry.slot.retire();
                false
            }
        });
    }

    pub(super) fn slots(
        &mut self,
        session: &str,
        servers: impl Iterator<Item = (Server, Fingerprint)>,
    ) -> Vec<(Server, Arc<Slot>)> {
        let now = Instant::now();
        self.entries.retain(|_, entry| {
            if Arc::strong_count(&entry.slot) == 1 && now.duration_since(entry.used_at) > IDLE_LIMIT
            {
                entry.slot.retire();
                false
            } else {
                true
            }
        });
        let slots = servers
            .map(|(server, fingerprint)| {
                let directory = self
                    .directories
                    .entry(fingerprint)
                    .or_insert_with(|| super::lazy::Directory::new(&server))
                    .clone();
                let entry = self
                    .entries
                    .entry((session.to_owned(), server.id.clone()))
                    .or_insert_with(|| Entry {
                        fingerprint,
                        used_at: now,
                        slot: Arc::new(Slot::new(directory)),
                        mobile_connection: server.mobile_connection.clone(),
                    });
                entry.used_at = now;
                (server, entry.slot.clone())
            })
            .collect();
        while self.directories.len() > MAX_CACHED_CONNECTIONS {
            let key = *self
                .directories
                .iter()
                .min_by_key(|(_, d)| d.created)
                .unwrap()
                .0;
            self.directories.remove(&key);
        }
        while self.entries.len() > MAX_CACHED_CONNECTIONS {
            let oldest = self
                .entries
                .iter()
                .filter(|(_, entry)| Arc::strong_count(&entry.slot) == 1)
                .min_by_key(|(_, entry)| entry.used_at)
                .map(|(key, _)| key.clone());
            let Some(oldest) = oldest else {
                break;
            };
            if let Some(entry) = self.entries.remove(&oldest) {
                entry.slot.retire();
            }
        }
        slots
    }

    pub(super) fn close(&mut self, session: Option<&str>) {
        if session.is_none() {
            self.directories.clear();
        }
        self.entries.retain(|(owner, _), entry| {
            if session.is_none_or(|session| owner == session) {
                entry.slot.retire();
                false
            } else {
                true
            }
        });
    }
}

pub(super) struct Binding {
    pub(super) slot: Arc<Slot>,
    pub(super) connection: Arc<Connection>,
    pub(super) id: String,
    pub(super) name: String,
}

impl Connection {
    pub(super) fn new(
        client: Client,
        redactor: Redactor,
        catalog: Catalog,
        bearer: Option<oauth::Bearer>,
    ) -> Self {
        Self {
            client,
            redactor,
            bearer,
            catalog: Mutex::new(catalog),
        }
    }

    pub(super) fn catalog(&self) -> (u64, Vec<Tool>) {
        let catalog = self.catalog.lock().unwrap();
        (catalog.generation, catalog.tools.clone())
    }

    pub(super) fn is_closed(&self) -> bool {
        self.client.is_closed()
            || self
                .bearer
                .as_ref()
                .is_some_and(|token| !token.is_current())
    }
}

impl Mounted {
    pub(crate) async fn refresh(&mut self) -> bool {
        let pending_changed = self.refresh_pending();
        let refreshes = self
            .bindings
            .values()
            .filter(|binding| binding.slot.is_retired() || binding.connection.needs_refresh())
            .map(|binding| {
                (
                    binding.id.clone(),
                    binding.connection.clone(),
                    binding.slot.clone(),
                )
            })
            .collect::<Vec<_>>();
        if refreshes.is_empty() {
            return pending_changed;
        }
        let mut jobs = tokio::task::JoinSet::new();
        for (id, connection, slot) in refreshes {
            jobs.spawn(async move {
                let outcome = if slot.is_retired() {
                    Err("MCP 服务配置已更新".into())
                } else {
                    timeout(CONNECT_TIMEOUT, connection.refresh())
                        .await
                        .unwrap_or_else(|_| Err("MCP 工具清单刷新超时".into()))
                };
                (id, outcome)
            });
        }
        let mut changed = BTreeMap::new();
        while let Some(Ok((id, outcome))) = jobs.join_next().await {
            changed.insert(id, outcome);
        }
        self.update_catalogs(changed);
        true
    }
}
