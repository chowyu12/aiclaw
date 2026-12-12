use std::{
    collections::HashMap,
    future::pending,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use serde_json::{Value, json};
use tokio::sync::oneshot;
use uuid::Uuid;

#[derive(Clone)]
pub(crate) struct Requests<T> {
    entries: Arc<Mutex<HashMap<String, Pending<T>>>>,
}

impl<T> Default for Requests<T> {
    fn default() -> Self {
        Self {
            entries: Arc::new(Mutex::new(HashMap::new())),
        }
    }
}

struct Pending<T> {
    payload: Value,
    answer: oneshot::Sender<Option<T>>,
    applying: Arc<AtomicBool>,
}

pub(crate) struct InFlight(Arc<AtomicBool>);

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum WaitError {
    Stopped,
    TimedOut,
    Unavailable,
}

impl<T> Requests<T> {
    pub(crate) fn snapshot(&self, id: &str) -> Option<Value> {
        self.entries
            .lock()
            .unwrap()
            .get(id)
            .map(|entry| entry.payload.clone())
    }

    pub(crate) fn start(&self, id: &str) -> Result<InFlight, String> {
        let entries = self.entries.lock().unwrap();
        let entry = entries.get(id).ok_or("配置请求已结束或正在保存")?;
        if entry.applying.swap(true, Ordering::AcqRel) {
            return Err("配置请求已结束或正在保存".into());
        }
        Ok(InFlight(entry.applying.clone()))
    }

    pub(crate) fn pending(&self) -> Vec<Value> {
        self.entries
            .lock()
            .unwrap()
            .values()
            .map(|entry| entry.payload.clone())
            .collect()
    }

    pub(crate) fn respond(&self, id: &str, answer: Option<T>) -> bool {
        self.entries
            .lock()
            .unwrap()
            .remove(id)
            .is_some_and(|entry| entry.answer.send(answer).is_ok())
    }

    pub(crate) fn respond_with(
        &self,
        id: &str,
        apply: impl FnOnce(&Value) -> Result<T, String>,
    ) -> Result<T, String>
    where
        T: Clone,
    {
        let mut entries = self.entries.lock().unwrap();
        let entry = entries.get(id).ok_or("配置请求已结束或正在保存")?;
        let result = apply(&entry.payload)?;
        entries
            .remove(id)
            .unwrap()
            .answer
            .send(Some(result.clone()))
            .map_err(|_| "配置请求已结束或正在保存")?;
        Ok(result)
    }

    pub(crate) async fn ask(
        &self,
        prefix: &str,
        method: &str,
        payload: Value,
        timeout: Option<Duration>,
        stop: &mut oneshot::Receiver<()>,
        notify: &(dyn Fn(Value) + Sync),
    ) -> Result<T, WaitError> {
        let id = format!("{prefix}_{}", Uuid::new_v4().simple());
        let (answer, mut response) = oneshot::channel();
        let mut snapshot = payload.clone();
        snapshot["id"] = json!(id);
        self.entries.lock().unwrap().insert(
            id.clone(),
            Pending {
                payload: snapshot,
                answer,
                applying: Arc::new(AtomicBool::new(false)),
            },
        );
        let pending_request = PendingRequest {
            requests: self,
            id: &id,
        };
        notify(json!({"jsonrpc":"2.0","id":id,"method":method,"params":payload}));
        let result = tokio::select! {
            biased;
            _ = stop => Err(WaitError::Stopped),
            reply = &mut response => reply.ok().flatten().ok_or(WaitError::Unavailable),
            _ = wait_deadline(timeout) => Err(WaitError::TimedOut),
        };
        drop(pending_request);
        if result.is_err() {
            notify(
                json!({"jsonrpc":"2.0","method":"host/requestCancelled","params":{"id":id,"method":method}}),
            );
        }
        result
    }
}

struct PendingRequest<'a, T> {
    requests: &'a Requests<T>,
    id: &'a str,
}

impl<T> Drop for PendingRequest<'_, T> {
    fn drop(&mut self) {
        self.requests.entries.lock().unwrap().remove(self.id);
    }
}

async fn wait_deadline(timeout: Option<Duration>) {
    match timeout {
        Some(duration) => tokio::time::sleep(duration).await,
        None => pending::<()>().await,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    #[tokio::test]
    async fn timeout_removes_pending_request_and_notifies_host() {
        let requests = Requests::<bool>::default();
        let events = Mutex::new(Vec::new());
        let (_cancel, mut stop) = oneshot::channel();
        let result = requests
            .ask(
                "question",
                "userInput/request",
                json!({}),
                Some(Duration::ZERO),
                &mut stop,
                &|event| events.lock().unwrap().push(event),
            )
            .await;
        assert_eq!(result, Err(WaitError::TimedOut));
        assert!(requests.pending().is_empty());
        let events = events.into_inner().unwrap();
        assert_eq!(events[1]["method"], "host/requestCancelled");
        assert_eq!(events[1]["params"]["id"], events[0]["id"]);
        assert!(!requests.respond(events[0]["id"].as_str().unwrap(), Some(true)));
    }
}
