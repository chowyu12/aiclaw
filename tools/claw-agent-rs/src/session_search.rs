use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::session_store;

const SEARCH_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_ACTIVE: usize = 128;

#[derive(Clone, Default)]
pub(crate) struct Searches(Arc<Mutex<State>>);

#[derive(Default)]
struct State {
    active: HashMap<String, CancellationToken>,
    pre_cancelled: HashMap<String, Instant>,
    closed: bool,
}

pub(crate) struct Search {
    owner: Searches,
    key: String,
    cancel: CancellationToken,
}

impl Searches {
    pub(crate) fn start(&self, id: &str) -> Result<Search, &'static str> {
        let mut state = self.0.lock().unwrap();
        let key = if id.is_empty() {
            format!("anonymous:{}", Uuid::new_v4())
        } else {
            format!("request:{id}")
        };
        if state.closed
            || state
                .pre_cancelled
                .remove(&key)
                .is_some_and(|until| until > Instant::now())
        {
            return Err("会话搜索已取消");
        }
        if state.active.len() >= MAX_ACTIVE && !state.active.contains_key(&key) {
            return Err("正在搜索的请求过多");
        }
        let cancel = CancellationToken::new();
        if let Some(previous) = state.active.insert(key.clone(), cancel.clone()) {
            previous.cancel();
        }
        Ok(Search {
            owner: self.clone(),
            key,
            cancel,
        })
    }

    pub(crate) fn cancel(&self, id: &str) {
        let key = format!("request:{id}");
        let mut state = self.0.lock().unwrap();
        if let Some(search) = state.active.get(&key) {
            search.cancel();
        } else {
            let now = Instant::now();
            state.pre_cancelled.retain(|_, until| *until > now);
            if state.pre_cancelled.len() < MAX_ACTIVE {
                state.pre_cancelled.insert(key, now + SEARCH_TIMEOUT);
            }
        }
    }

    pub(crate) fn shutdown(&self) {
        let mut state = self.0.lock().unwrap();
        state.closed = true;
        for (_, token) in state.active.drain() {
            token.cancel();
        }
        state.pre_cancelled.clear();
    }
}

impl Drop for Search {
    fn drop(&mut self) {
        self.cancel.cancel();
        let mut state = self.owner.0.lock().unwrap();
        if state.active.get(&self.key) == Some(&self.cancel) {
            state.active.remove(&self.key);
        }
    }
}

impl Search {
    pub(crate) async fn run(
        self,
        data_home: PathBuf,
        request_id: String,
        keyword: String,
        emit: Arc<dyn Fn(Value) + Send + Sync>,
    ) -> Result<Value, &'static str> {
        let cancel = self.cancel.clone();
        let job = tokio::task::spawn_blocking(move || {
            let partial = (!request_id.is_empty()).then_some(
                |sessions: &[session_store::SessionSummary]| {
                    if !cancel.is_cancelled() {
                        emit(
                            json!({"jsonrpc":"2.0","method":"session/searchPartial","params":{
                                "requestId":request_id,"keyword":keyword,"sessions":sessions,
                            }}),
                        );
                    }
                },
            );
            session_store::search_sessions(&data_home, &keyword, &cancel, partial)
        });
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => Err("会话搜索已取消"),
            _ = tokio::time::sleep(SEARCH_TIMEOUT) => Err("会话搜索超时"),
            result = job => match result {
                Ok(Ok(sessions)) => Ok(json!({"sessions":sessions})),
                _ => Err("无法搜索会话"),
            },
        }
    }
}
